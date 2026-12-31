# Copyright 2026 AsterSQL.
"""Task 10: Transaction-local setting (SET LOCAL search_path) revert & isolation.

Verifies over real dual-entry TCP listeners (system libpq + raw PG wire + real MySQL wire):
- Unique DB D (t.v = 10) and sentinel DB E (t.v = 90) share the same AsterSQL Server.
- Bidirectional RW + catalog/column-origin checks prove PG `public.t` maps to MySQL `D.t`
  while `E.t` remains an untouched sentinel.
- PG A (`dbname=D`, starts at `search_path = public`), PG B (`dbname=D`, starts at `public`),
  and MySQL M (`database=D`) all run at `READ COMMITTED` with MySQL `autocommit = 1`.
- Commit & Rollback paths (Simple & Extended `SET LOCAL search_path TO pg_catalog, public`,
  across libpq `default`, `3.0`, `3.2`):
  - A->M->A interleaving inside transaction: A observes `search_path = 'pg_catalog, public'`
    (`SHOW search_path`, `current_setting('search_path')`, reused prepared statement) AND
    distinguishable actual behavior (`current_schema() == 'pg_catalog'`, while unqualified `t`
    still resolves to `public.t` with matching `table` OID and `v = 10` in text & binary);
    M observes unchanged `@@sql_mode`, `CHAR_LENGTH('a\nb') == '3'`, `D.t == 10` (`COM_QUERY` & `COM_STMT`),
    and `E.t == 90`; A re-verifies in-tx state; B observes unchanged `public` / `current_schema() == 'public'`.
  - After `COMMIT` or `ROLLBACK`: A reverts to `public` / `current_schema() == 'public'` / `'I'`,
    while B and M remain completely unchanged.
- M->A->M interleaving (`default`, `3.0`, `3.2`):
  - M mutates `@@sql_mode` (toggling `NO_BACKSLASH_ESCAPES`) and confirms actual query behavior
    `SELECT CHAR_LENGTH('a\nb') AS esc_len` changes (`'3'` <-> `'4'`); A & B remain unchanged (`public`).
  - While M keeps the toggled `sql_mode`, A runs `BEGIN` + `SET LOCAL search_path TO pg_catalog, public`
    and `COMMIT`: A changes & reverts, B stays `public`, M stays at toggled `sql_mode` & behavior.
  - M restores baseline `@@sql_mode` and confirms restoration.
- Outside-transaction variant:
  - libpq (`default`, `3.0`, `3.2`, Simple & Extended `PQexecParams`): idle `'I'` `SET LOCAL`
    returns `PGRES_COMMAND_OK` (`SET`) with NO persistent change on A, B, or M.
  - Raw PG wire (`PROTOCOL_VERSION_30` & `PROTOCOL_VERSION_32`, Simple `Q` & Extended
    `Parse`/`Bind`/`Execute`/`Sync`): observes `NoticeResponse ('N')` WARNING with SQLSTATE
    `25P01`, `CommandComplete ('C') == 'SET'`, `ReadyForQuery ('Z') == 'I'`, and no persistent
    change to `SHOW search_path` or `current_schema()`.
- Real differential replay against PostgreSQL reference (`PG18_REFERENCE_DSN`, dual connections
  + raw wire 3.0/3.2) and MySQL reference (`MYSQL8_REFERENCE_HOST`/`PORT`) using dedicated
  ephemeral objects dropped and verified absent in `finally`.
- Failure-safe restoration (checks pre-restore state before rolling back & restoring initial
  values) and independent post-run connection verification before marking cleanup verified.
"""
from __future__ import annotations

import os
from pathlib import Path
import shlex
import struct
import sys
from typing import Any
from urllib.parse import urlparse

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg20_coexist_common import (  # noqa: E402
    MYSQL_TYPE_LONG,
    OID_INT4,
    OID_TEXT,
    PGRES_COMMAND_OK,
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
    redact_text,
)

CAPABILITY = "SESSION-IDENTITY.set_local_search_path_revert"
OID_NAME = 19
LOCAL_TARGET_PATH = "pg_catalog, public"


def _expected_current_schema(search_path: str) -> str:
    return "pg_catalog" if search_path == LOCAL_TARGET_PATH else "public"


def _sql_mode_tokens(mode: str) -> set[str]:
    return {tok.strip().upper() for tok in mode.split(",") if tok.strip()}


def _compute_toggled_sql_mode(base_mode: str) -> tuple[str, str, str]:
    """Return (toggled_mode, base_esc_len, toggled_esc_len) for `SELECT CHAR_LENGTH('a\\nb') AS esc_len`."""
    tokens = [tok.strip() for tok in base_mode.split(",") if tok.strip()]
    has_no_bs = any(tok.upper() == "NO_BACKSLASH_ESCAPES" for tok in tokens)
    if has_no_bs:
        toggled_tokens = [tok for tok in tokens if tok.upper() != "NO_BACKSLASH_ESCAPES"]
        return ",".join(toggled_tokens), "4", "3"
    toggled_tokens = tokens + ["NO_BACKSLASH_ESCAPES"]
    return ",".join(toggled_tokens), "3", "4"


def _assert_pg_int4_field(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_name: str,
    expected_format: int,
    *,
    expected_table: int | None = None,
    expected_attribute: int | None = 2,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}expected PGRES_TUPLES_OK: {obs}")
    fields = pg_field_meta(obs)
    h.check(len(fields) == 1, f"{prefix}expected 1 PG field: {fields}")
    f = fields[0]
    h.check(f["name"] == expected_name, f"{prefix}PG field name mismatch: {f}")
    h.check(f["oid"] == OID_INT4, f"{prefix}PG field oid mismatch: {f}")
    h.check(f["size"] == 4, f"{prefix}PG field size mismatch: {f}")
    h.check(f["mod"] == -1, f"{prefix}PG field mod mismatch: {f}")
    h.check(f["format"] == expected_format, f"{prefix}PG field format mismatch: {f}")
    h.check(f["table"] > 0, f"{prefix}PG table column must carry non-zero table OID: {f}")
    if expected_table is not None:
        h.check(
            f["table"] == expected_table,
            f"{prefix}PG table OID drifted: expected={expected_table}, got={f}",
        )
    if expected_attribute is not None:
        h.check(
            f["attribute"] == expected_attribute,
            f"{prefix}PG attribute num mismatch: expected={expected_attribute}, got={f}",
        )
    return f


def _assert_pg_text_expr_field(
    h: CoexistHarness,
    obs: dict[str, Any],
    *,
    expected_name: str | None = None,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}expected PGRES_TUPLES_OK: {obs}")
    fields = pg_field_meta(obs)
    h.check(len(fields) == 1, f"{prefix}expected 1 PG text field: {fields}")
    f = fields[0]
    if expected_name is not None:
        h.check(f["name"] == expected_name, f"{prefix}PG text field name mismatch: {f}")
    h.check(f["oid"] == OID_TEXT, f"{prefix}PG text field oid must be 25: {f}")
    h.check(f["size"] == -1, f"{prefix}PG text field size must be -1: {f}")
    h.check(f["mod"] == -1, f"{prefix}PG text field mod must be -1: {f}")
    h.check(f["format"] == 0, f"{prefix}PG text field format must be 0: {f}")
    h.check(f["table"] == 0, f"{prefix}PG expr table OID must be 0: {f}")
    h.check(f["attribute"] == 0, f"{prefix}PG expr attribute must be 0: {f}")
    return f


def _assert_pg_name_expr_field(
    h: CoexistHarness,
    obs: dict[str, Any],
    *,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}expected PGRES_TUPLES_OK: {obs}")
    fields = pg_field_meta(obs)
    h.check(len(fields) == 1, f"{prefix}expected 1 PG name field: {fields}")
    f = fields[0]
    h.check(f["oid"] == OID_NAME, f"{prefix}PG name field oid must be 19: {f}")
    h.check(f["size"] == 64, f"{prefix}PG name field size must be 64: {f}")
    h.check(f["mod"] == -1, f"{prefix}PG name field mod must be -1: {f}")
    h.check(f["format"] == 0, f"{prefix}PG name field format must be 0: {f}")
    h.check(f["table"] == 0, f"{prefix}PG name expr table OID must be 0: {f}")
    h.check(f["attribute"] == 0, f"{prefix}PG name expr attribute must be 0: {f}")
    return f


def _assert_mysql_int_col(
    h: CoexistHarness,
    res: dict[str, Any],
    expected_schema: str,
    *,
    expected_table: str = "t",
    expected_name: str = "v",
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(bool(res["ok"]), f"{prefix}MySQL query failed: {res}")
    h.check(res["warnings"] == 0, f"{prefix}unexpected MySQL warnings: {res}")
    cols = mysql_col_meta(res)
    h.check(len(cols) == 1, f"{prefix}expected 1 MySQL column: {cols}")
    c = cols[0]
    h.check(c["catalog"] == "def", f"{prefix}MySQL catalog mismatch: {c}")
    h.check(
        c["schema"] == expected_schema,
        f"{prefix}MySQL schema mismatch: expected={expected_schema}, got={c}",
    )
    h.check(c["table"] == expected_table and c["org_table"] == expected_table, f"{prefix}MySQL table mismatch: {c}")
    h.check(c["name"] == expected_name and c["org_name"] == expected_name, f"{prefix}MySQL col name mismatch: {c}")
    h.check(c["type_code"] == MYSQL_TYPE_LONG, f"{prefix}MySQL type_code mismatch: {c}")
    h.check(c["charset"] == 63, f"{prefix}MySQL charset mismatch: {c}")
    h.check(c["decimals"] == 0, f"{prefix}MySQL decimals mismatch: {c}")
    h.check(c["length"] > 0, f"{prefix}MySQL length mismatch: {c}")
    return c


def _assert_mysql_ordered_t(
    h: CoexistHarness,
    my_m: MysqlWireClient,
    db_name: str,
    expected_v: str,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    ordered = h.mysql_read_ordered_rows(my_m, db_name, "t")
    h.check(ordered["rows"] == [["1", expected_v]], f"{prefix}ordered {db_name}.t mismatch: {ordered}")
    h.check(ordered["warnings"] == 0, f"{prefix}ordered {db_name}.t warnings: {ordered}")
    h.check(len(ordered["columns"]) == 2, f"{prefix}ordered {db_name}.t col count: {ordered}")
    for idx, exp_name in enumerate(("id", "v")):
        col = ordered["columns"][idx]
        h.check(col["catalog"] == "def", f"{prefix}ordered col[{idx}] catalog: {col}")
        h.check(col["schema"] == db_name, f"{prefix}ordered col[{idx}] schema: {col}")
        h.check(col["table"] == "t" and col["org_table"] == "t", f"{prefix}ordered col[{idx}] table: {col}")
        h.check(col["name"] == exp_name and col["org_name"] == exp_name, f"{prefix}ordered col[{idx}] name: {col}")
        h.check(col["type_code"] == MYSQL_TYPE_LONG, f"{prefix}ordered col[{idx}] type_code: {col}")
    return ordered


def _assert_pg_search_path_and_read(
    h: CoexistHarness,
    conn: Any,
    expected_path: str,
    expected_tx: str,
    *,
    table_name: str = "t",
    expected_table_oid: int | None = None,
    val_stmt: str | None = None,
    sp_stmt: str | None = None,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    actual_tx = h.pg_tx_status(conn)
    h.check(actual_tx == expected_tx, f"{prefix}PG tx_status: expected={expected_tx}, got={actual_tx}")

    # 1. SHOW search_path
    show_sp = h.pg_exec_ok(conn, "SHOW search_path")
    show_field = _assert_pg_text_expr_field(h, show_sp, expected_name="search_path", context=f"{context}.show_sp")
    h.check(show_sp["rows_text"] == [[expected_path]], f"{prefix}SHOW search_path: expected={expected_path!r}, got={show_sp}")
    h.check(show_sp["command"] == "SHOW", f"{prefix}SHOW command tag: {show_sp}")

    # 2. current_setting('search_path')
    cur_sp = h.pg_exec_ok(conn, "SELECT current_setting('search_path')")
    cur_sp_field = _assert_pg_text_expr_field(h, cur_sp, context=f"{context}.cur_sp")
    h.check(cur_sp["rows_text"] == [[expected_path]], f"{prefix}current_setting: expected={expected_path!r}, got={cur_sp}")

    # 3. Distinguishable behavioral query: current_schema() shifts between 'public' and 'pg_catalog'
    expected_schema = _expected_current_schema(expected_path)
    cur_schema = h.pg_exec_ok(conn, "SELECT current_schema()")
    cur_schema_field = _assert_pg_name_expr_field(h, cur_schema, context=f"{context}.cur_schema")
    h.check(
        cur_schema["rows_text"] == [[expected_schema]],
        f"{prefix}current_schema(): expected={expected_schema!r}, got={cur_schema}",
    )

    # 4. Unqualified table read (Simple)
    val_simple = h.pg_exec_ok(conn, f"SELECT v FROM {table_name} WHERE id = 1")
    val_simple_field = _assert_pg_int4_field(
        h,
        val_simple,
        "v",
        0,
        expected_table=expected_table_oid,
        expected_attribute=2,
        context=f"{context}.val_simple",
    )
    h.check(val_simple["rows_text"] == [["10"]], f"{prefix}val_simple rows: {val_simple}")

    # 5. Unqualified table read (Extended PQexecParams text & binary)
    expected_bin_hex = struct.pack("!i", 10).hex()
    val_params_txt = h.pg_exec_params(
        conn,
        f"SELECT v FROM {table_name} WHERE id = $1::int4",
        param_types=[OID_INT4],
        param_values=["1"],
        param_formats=[0],
        result_format=0,
    )
    val_params_txt_field = _assert_pg_int4_field(
        h,
        val_params_txt,
        "v",
        0,
        expected_table=expected_table_oid,
        expected_attribute=2,
        context=f"{context}.val_params_txt",
    )
    h.check(val_params_txt["rows_text"] == [["10"]], f"{prefix}val_params_txt rows: {val_params_txt}")

    val_params_bin = h.pg_exec_params(
        conn,
        f"SELECT v FROM {table_name} WHERE id = $1::int4",
        param_types=[OID_INT4],
        param_values=[struct.pack("!i", 1)],
        param_formats=[1],
        result_format=1,
    )
    val_params_bin_field = _assert_pg_int4_field(
        h,
        val_params_bin,
        "v",
        1,
        expected_table=expected_table_oid,
        expected_attribute=2,
        context=f"{context}.val_params_bin",
    )
    h.check(val_params_bin["rows"] == [[expected_bin_hex]], f"{prefix}val_params_bin rows: {val_params_bin}")

    out: dict[str, Any] = {
        "tx_status": h.pg_tx_status(conn),
        "show_search_path": {
            "value": show_sp["rows_text"][0][0],
            "command": show_sp["command"],
            "field": show_field,
        },
        "current_setting": {
            "value": cur_sp["rows_text"][0][0],
            "command": cur_sp["command"],
            "field": cur_sp_field,
        },
        "current_schema": {
            "value": cur_schema["rows_text"][0][0],
            "command": cur_schema["command"],
            "field": cur_schema_field,
        },
        "val_simple": {
            "rows": val_simple["rows_text"],
            "raw_hex": val_simple["rows"][0][0],
            "command": val_simple["command"],
            "field": val_simple_field,
        },
        "val_params_text": {
            "rows": val_params_txt["rows_text"],
            "raw_hex": val_params_txt["rows"][0][0],
            "field": val_params_txt_field,
        },
        "val_params_binary": {
            "rows_hex": val_params_bin["rows"],
            "field": val_params_bin_field,
        },
    }

    # 6. Optional reused prepared statements (setting + value text/binary)
    if sp_stmt is not None:
        sp_prep = h.pg_exec_prepared(conn, sp_stmt, result_format=0)
        sp_prep_field = _assert_pg_text_expr_field(h, sp_prep, context=f"{context}.sp_prep")
        h.check(
            sp_prep["rows_text"] == [[expected_path]],
            f"{prefix}sp_prep rows: expected=[[expected_path]], got={sp_prep}",
        )
        out["sp_prepared"] = {"rows": sp_prep["rows_text"], "field": sp_prep_field}

    if val_stmt is not None:
        val_prep_txt = h.pg_exec_prepared(
            conn, val_stmt, param_values=["1"], param_formats=[0], result_format=0
        )
        val_prep_txt_field = _assert_pg_int4_field(
            h,
            val_prep_txt,
            "v",
            0,
            expected_table=expected_table_oid,
            expected_attribute=2,
            context=f"{context}.val_prep_txt",
        )
        h.check(val_prep_txt["rows_text"] == [["10"]], f"{prefix}val_prep_txt rows: {val_prep_txt}")

        val_prep_bin = h.pg_exec_prepared(
            conn, val_stmt, param_values=[struct.pack("!i", 1)], param_formats=[1], result_format=1
        )
        val_prep_bin_field = _assert_pg_int4_field(
            h,
            val_prep_bin,
            "v",
            1,
            expected_table=expected_table_oid,
            expected_attribute=2,
            context=f"{context}.val_prep_bin",
        )
        h.check(val_prep_bin["rows"] == [[expected_bin_hex]], f"{prefix}val_prep_bin rows: {val_prep_bin}")
        out["val_prepared_text"] = {"rows": val_prep_txt["rows_text"], "field": val_prep_txt_field}
        out["val_prepared_binary"] = {"rows_hex": val_prep_bin["rows"], "field": val_prep_bin_field}

    return out


def _assert_mysql_state(
    h: CoexistHarness,
    my_m: MysqlWireClient,
    expected_sql_mode: str,
    expected_pipe_eval: str,
    *,
    db_d: str,
    db_e: str | None = None,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    mode_res = h.mysql_ok(my_m, "SELECT @@sql_mode")
    h.check(mode_res["warnings"] == 0, f"{prefix}MySQL @@sql_mode warnings: {mode_res}")
    actual_mode = mode_res["rows"][0][0] or ""
    h.check(
        _sql_mode_tokens(actual_mode) == _sql_mode_tokens(expected_sql_mode),
        f"{prefix}MySQL @@sql_mode mismatch: expected={expected_sql_mode!r}, got={mode_res}",
    )
    mode_col = mysql_col_meta(mode_res)[0]

    # Distinguishable behavioral query reflecting NO_BACKSLASH_ESCAPES in @@sql_mode
    pipe_res = h.mysql_ok(my_m, r"SELECT CHAR_LENGTH('a\nb') AS esc_len")
    h.check(pipe_res["warnings"] == 0, f"{prefix}MySQL esc_len warnings: {pipe_res}")
    h.check(
        pipe_res["rows"] == [[expected_pipe_eval]],
        f"{prefix}MySQL CHAR_LENGTH('a\\nb') mismatch: expected={expected_pipe_eval!r}, got={pipe_res}",
    )
    pipe_col = mysql_col_meta(pipe_res)[0]

    plain = h.mysql_ok(my_m, f"SELECT v FROM `{db_d}`.`t` WHERE id = 1")
    plain_col = _assert_mysql_int_col(h, plain, db_d, context=f"{context}.plain_d")
    h.check(plain["rows"] == [["10"]], f"{prefix}MySQL plain D.t: {plain}")

    prep = my_m.stmt_prepare(f"SELECT v FROM `{db_d}`.`t` WHERE id = ?")
    h.check(
        bool(prep["ok"]) and prep["num_params"] == 1 and prep["num_columns"] == 1,
        f"{prefix}MySQL stmt_prepare failed: {prep}",
    )
    stmt_id = prep["stmt_id"]
    try:
        exec_p = my_m.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
        prep_col = _assert_mysql_int_col(h, exec_p, db_d, context=f"{context}.prep_d")
        h.check(exec_p["rows"] == [["10"]], f"{prefix}MySQL prep D.t: {exec_p}")
        prep_obs = {
            "stmt_id": stmt_id,
            "rows": exec_p["rows"],
            "warnings": exec_p["warnings"],
            "status_flags": exec_p["status_flags"],
            "column": prep_col,
        }
    finally:
        my_m.stmt_close(stmt_id)

    ordered_d = _assert_mysql_ordered_t(h, my_m, db_d, "10", context=f"{context}.ordered_d")
    out: dict[str, Any] = {
        "sql_mode": mode_res["rows"][0][0],
        "sql_mode_col": mode_col,
        "sql_mode_status_flags": mode_res["status_flags"],
        "pipe_eval": {
            "value": pipe_res["rows"][0][0],
            "warnings": pipe_res["warnings"],
            "status_flags": pipe_res["status_flags"],
            "column": pipe_col,
        },
        "plain_d": {
            "rows": plain["rows"],
            "warnings": plain["warnings"],
            "status_flags": plain["status_flags"],
            "column": plain_col,
        },
        "prepared_d": prep_obs,
        "ordered_d": ordered_d,
    }
    if db_e is not None:
        out["sentinel_e_ordered"] = _assert_mysql_ordered_t(
            h, my_m, db_e, "90", context=f"{context}.ordered_e"
        )
    return out


def _verify_mapping_and_identity(
    h: CoexistHarness,
    pg_a: Any,
    pg_b: Any,
    my_m: MysqlWireClient,
    mode_name: str,
) -> tuple[int, dict[str, Any]]:
    """Verify full session identity, catalog mapping, and bidirectional RW proof (public.t == D.t)."""
    pg_a_ctx = h.capture_pg_session_context(pg_a)
    pg_b_ctx = h.capture_pg_session_context(pg_b)
    my_ctx = h.capture_mysql_session_context(my_m)

    for label, ctx in (("pg_a", pg_a_ctx), ("pg_b", pg_b_ctx)):
        h.check(ctx["db"] == h.db_d, f"{label} db mismatch: {ctx}")
        h.check(ctx["current_database"] == h.db_d, f"{label} current_database mismatch: {ctx}")
        h.check(ctx["current_schema"] == "public", f"{label} current_schema mismatch: {ctx}")
        h.check(ctx["protocol_version"] >= 3, f"{label} protocol_version: {ctx}")
        h.check(ctx["tx_status"] == "I", f"{label} initial tx_status: {ctx}")
        h.check(ctx["transaction_isolation"] == "read committed", f"{label} iso: {ctx}")
    h.check(
        pg_a_ctx["backend_pid"] != pg_b_ctx["backend_pid"],
        f"PG A and B must be distinct physical connections: {pg_a_ctx['backend_pid']} vs {pg_b_ctx['backend_pid']}",
    )
    h.check(my_ctx["database"] == h.db_d, f"MySQL initial db mismatch: {my_ctx}")
    h.check(my_ctx["transaction_isolation"] == "READ-COMMITTED", f"MySQL iso: {my_ctx}")
    h.check(my_ctx["autocommit"] == "1", f"MySQL autocommit: {my_ctx}")

    my_cat = h.mysql_ok(
        my_m,
        "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
        f"WHERE TABLE_SCHEMA IN ('{h.db_d}', '{h.db_e}') AND TABLE_NAME = 't' "
        "ORDER BY TABLE_SCHEMA",
    )
    h.check(
        my_cat["rows"] == sorted([[h.db_d, "t"], [h.db_e, "t"]]),
        f"MySQL catalog mapping mismatch: {my_cat}",
    )

    pg_init = h.pg_read_ordered_rows(pg_a, "public.t")
    h.check(pg_init["rows_text"] == [["1", "10"]], f"PG init public.t: {pg_init}")
    table_oid = pg_init["fields"][1]["table"]
    h.check(table_oid > 0, f"PG public.t table OID must be > 0: {pg_init['fields']}")

    my_d_init = _assert_mysql_ordered_t(h, my_m, h.db_d, "10", context=f"{mode_name}.init_d")
    my_e_init = _assert_mysql_ordered_t(h, my_m, h.db_e, "90", context=f"{mode_name}.init_e")

    # Bidirectional RW proof: PG writes 10 -> 14, MySQL observes D.t == 14 & E.t == 90;
    # MySQL restores 14 -> 10, PG A & B observe public.t == 10 & E.t == 90.
    pg_upd = h.pg_exec_ok(pg_a, "UPDATE public.t SET v = 14 WHERE id = 1")
    h.check(pg_upd["command"] == "UPDATE 1" and pg_upd["cmd_tuples"] == "1", f"PG bidir upd: {pg_upd}")
    my_d_after_pg = _assert_mysql_ordered_t(h, my_m, h.db_d, "14", context=f"{mode_name}.bidir_d14")
    my_e_after_pg = _assert_mysql_ordered_t(h, my_m, h.db_e, "90", context=f"{mode_name}.bidir_e90")

    my_upd = h.mysql_ok(my_m, f"UPDATE `{h.db_d}`.`t` SET v = 10 WHERE id = 1")
    h.check(my_upd["affected_rows"] == 1, f"MySQL bidir restore upd: {my_upd}")
    pg_a_after_my = h.pg_read_ordered_rows(pg_a, "public.t")
    pg_b_after_my = h.pg_read_ordered_rows(pg_b, "public.t")
    h.check(pg_a_after_my["rows_text"] == [["1", "10"]], f"PG A bidir restore read: {pg_a_after_my}")
    h.check(pg_b_after_my["rows_text"] == [["1", "10"]], f"PG B bidir restore read: {pg_b_after_my}")
    my_e_after_my = _assert_mysql_ordered_t(h, my_m, h.db_e, "90", context=f"{mode_name}.bidir_e90_final")

    return table_oid, {
        "mode": mode_name,
        "server_pid": h.server_pid,
        "pg_port": h.pg_port,
        "mysql_port": h.mysql_port,
        "pg_a_session": pg_a_ctx,
        "pg_b_session": pg_b_ctx,
        "mysql_session": my_ctx,
        "mysql_catalog_rows": my_cat["rows"],
        "pg_table_oid": table_oid,
        "pg_init_ordered": pg_init,
        "mysql_d_init_ordered": my_d_init,
        "mysql_e_init_ordered": my_e_init,
        "bidirectional_rw_proof": {
            "pg_update_cmd": pg_upd["command"],
            "mysql_d_observed_14": my_d_after_pg["rows"],
            "mysql_e_sentinel_after_pg": my_e_after_pg["rows"],
            "mysql_restore_affected_rows": my_upd["affected_rows"],
            "pg_a_observed_10": pg_a_after_my["rows_text"],
            "pg_b_observed_10": pg_b_after_my["rows_text"],
            "mysql_e_sentinel_after_mysql": my_e_after_my["rows"],
        },
    }


def _collect_wire_describe_evidence(h: CoexistHarness) -> None:
    """Capture raw PG wire ParameterDescription and RowDescription across v3.0 and v3.2."""
    for proto_ver, label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
        wire = h.open_pg_wire(dbname=h.db_d, version=proto_ver)
        try:
            wire.send_msg(
                b"P",
                build_parse(
                    "w_t10_sp",
                    "SELECT current_setting('search_path')",
                    [],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_t10_sp"))
            wire.send_msg(
                b"P",
                build_parse(
                    "w_t10_schema",
                    "SELECT current_schema()",
                    [],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_t10_schema"))
            wire.send_msg(
                b"P",
                build_parse(
                    "w_t10_val",
                    "SELECT v FROM t WHERE id = $1::int4",
                    [OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_t10_val"))
            wire.send_msg(b"C", build_close("S", "w_t10_sp"))
            wire.send_msg(b"C", build_close("S", "w_t10_schema"))
            wire.send_msg(b"C", build_close("S", "w_t10_val"))
            wire.send_msg(b"S", b"")
            msgs = wire.read_until_ready()
            h.check(bool(msgs) and msgs[-1] == (b"Z", b"I"), f"wire describe Z ({label}): {msgs}")
            h.check(not any(tag == b"E" for tag, _ in msgs), f"wire describe err ({label}): {msgs}")

            param_descs = [parse_param_desc(body) for tag, body in msgs if tag == b"t"]
            row_descs = [parse_row_desc(body) for tag, body in msgs if tag == b"T"]
            h.check(param_descs == [[], [], [OID_INT4]], f"wire param_descs ({label}): {param_descs}")
            h.check(len(row_descs) == 3, f"wire row_descs count ({label}): {row_descs}")
            sp_rd, schema_rd, val_rd = row_descs
            h.check(
                len(sp_rd) == 1
                and sp_rd[0]["oid"] == OID_TEXT
                and sp_rd[0]["size"] == -1,
                f"wire sp row_desc ({label}): {sp_rd}",
            )
            h.check(
                len(schema_rd) == 1
                and schema_rd[0]["oid"] == OID_NAME
                and schema_rd[0]["size"] == 64,
                f"wire schema row_desc ({label}): {schema_rd}",
            )
            h.check(
                len(val_rd) == 1
                and val_rd[0]["name"] == "v"
                and val_rd[0]["oid"] == OID_INT4
                and val_rd[0]["size"] == 4
                and val_rd[0]["mod"] == -1
                and val_rd[0]["table"] > 0
                and val_rd[0]["attribute"] == 2,
                f"wire val row_desc ({label}): {val_rd}",
            )

            h.record_case(
                f"t10_wire_describe_{label}",
                {
                    "protocol": label,
                    "param_descs": param_descs,
                    "sp_row_desc": sp_rd,
                    "schema_row_desc": schema_rd,
                    "val_row_desc": val_rd,
                },
                category="probe",
                capability=CAPABILITY,
                dialect="pg",
                local_passed=True,
                cleanup_verified=True,
            )
        finally:
            h.close_pg_wire(wire, graceful=True)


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


def _probe_wire_outside_tx_notice(
    h: CoexistHarness,
    wire: RawPgWire,
    label: str,
    *,
    context: str = "",
) -> dict[str, Any]:
    """Send outside-tx SET LOCAL over BOTH Simple (Q) and Extended (Parse/Bind/Execute/Sync)
    on an already-started RawPgWire connection, capturing NoticeResponse 25P01 and no change."""
    prefix = f"[{context}] " if context else ""

    # 1. Reset baseline search_path = public
    wire.send_msg(b"Q", b"SET search_path TO public\0")
    setup_msgs = wire.read_until_ready()
    h.check(bool(setup_msgs) and setup_msgs[-1] == (b"Z", b"I"), f"{prefix}wire setup Z: {setup_msgs}")
    h.check(not any(tag == b"E" for tag, _ in setup_msgs), f"{prefix}wire setup err: {setup_msgs}")

    # 2. Simple Q: SET LOCAL search_path TO pg_catalog, public
    wire.send_msg(b"Q", f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}\0".encode("utf-8"))
    simple_msgs = wire.read_until_ready()
    h.check(bool(simple_msgs) and simple_msgs[-1] == (b"Z", b"I"), f"{prefix}wire simple Z: {simple_msgs}")
    h.check(not any(tag == b"E" for tag, _ in simple_msgs), f"{prefix}wire simple err: {simple_msgs}")
    simple_notices = [parse_error_fields(body) for tag, body in simple_msgs if tag == b"N"]
    simple_cmds = [body.rstrip(b"\x00").decode("utf-8", errors="replace") for tag, body in simple_msgs if tag == b"C"]
    h.check(bool(simple_notices), f"{prefix}expected simple NoticeResponse 25P01: {simple_msgs!r}")
    h.check(any(n.get("C") == "25P01" for n in simple_notices), f"{prefix}simple SQLSTATE 25P01: {simple_notices}")
    h.check(
        any(n.get("V") == "WARNING" or n.get("S") == "WARNING" for n in simple_notices),
        f"{prefix}simple severity WARNING: {simple_notices}",
    )
    h.check(simple_cmds == ["SET"], f"{prefix}simple CommandComplete: {simple_cmds}")

    wire.send_msg(b"Q", b"SHOW search_path\0")
    show1 = wire.read_until_ready()
    h.check(bool(show1) and show1[-1] == (b"Z", b"I"), f"{prefix}wire show1 Z: {show1}")
    rows1 = [parse_data_row(body) for tag, body in show1 if tag == b"D"]
    h.check(rows1 == [[b"public"]], f"{prefix}wire show1 after simple SET LOCAL: {rows1}")

    wire.send_msg(b"Q", b"SELECT current_schema()\0")
    schema1 = wire.read_until_ready()
    h.check(bool(schema1) and schema1[-1] == (b"Z", b"I"), f"{prefix}wire schema1 Z: {schema1}")
    srows1 = [parse_data_row(body) for tag, body in schema1 if tag == b"D"]
    h.check(srows1 == [[b"public"]], f"{prefix}wire current_schema1 after simple SET LOCAL: {srows1}")

    # 3. Extended Parse/Bind/Execute/Close/Sync: SET LOCAL search_path TO pg_catalog, public
    stmt_name = f"w_t10_set_local_{label.replace('.', '_')}"
    wire.send_msg(b"P", build_parse(stmt_name, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}", []))
    wire.send_msg(b"B", build_bind("", stmt_name, [], [], []))
    wire.send_msg(b"E", build_execute("", 0))
    wire.send_msg(b"C", build_close("S", stmt_name))
    wire.send_msg(b"S", b"")
    ext_msgs = wire.read_until_ready()
    h.check(bool(ext_msgs) and ext_msgs[-1] == (b"Z", b"I"), f"{prefix}wire ext Z: {ext_msgs}")
    h.check(not any(tag == b"E" for tag, _ in ext_msgs), f"{prefix}wire ext err: {ext_msgs}")
    ext_notices = [parse_error_fields(body) for tag, body in ext_msgs if tag == b"N"]
    ext_cmds = [body.rstrip(b"\x00").decode("utf-8", errors="replace") for tag, body in ext_msgs if tag == b"C"]
    h.check(bool(ext_notices), f"{prefix}expected extended NoticeResponse 25P01: {ext_msgs!r}")
    h.check(any(n.get("C") == "25P01" for n in ext_notices), f"{prefix}ext SQLSTATE 25P01: {ext_notices}")
    h.check(
        any(n.get("V") == "WARNING" or n.get("S") == "WARNING" for n in ext_notices),
        f"{prefix}ext severity WARNING: {ext_notices}",
    )
    h.check(ext_cmds == ["SET"], f"{prefix}ext CommandComplete: {ext_cmds}")

    wire.send_msg(b"Q", b"SHOW search_path\0")
    show2 = wire.read_until_ready()
    h.check(bool(show2) and show2[-1] == (b"Z", b"I"), f"{prefix}wire show2 Z: {show2}")
    rows2 = [parse_data_row(body) for tag, body in show2 if tag == b"D"]
    h.check(rows2 == [[b"public"]], f"{prefix}wire show2 after ext SET LOCAL: {rows2}")

    wire.send_msg(b"Q", b"SELECT current_schema()\0")
    schema2 = wire.read_until_ready()
    h.check(bool(schema2) and schema2[-1] == (b"Z", b"I"), f"{prefix}wire schema2 Z: {schema2}")
    srows2 = [parse_data_row(body) for tag, body in schema2 if tag == b"D"]
    h.check(srows2 == [[b"public"]], f"{prefix}wire current_schema2 after ext SET LOCAL: {srows2}")

    return {
        "wire_version": label,
        "simple": {
            "notices": simple_notices,
            "commands": simple_cmds,
            "ready_state": "I",
            "show_search_path": rows1[0][0].decode("utf-8"),
            "current_schema": srows1[0][0].decode("utf-8"),
        },
        "extended": {
            "notices": ext_notices,
            "commands": ext_cmds,
            "ready_state": "I",
            "show_search_path": rows2[0][0].decode("utf-8"),
            "current_schema": srows2[0][0].decode("utf-8"),
        },
    }


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay COMMIT, ROLLBACK, cross-connection isolation, and outside-tx libpq + raw wire
    3.0/3.2 WARNING 25P01 on real PostgreSQL reference using two independent connections."""
    pg_ref_a = h.open_pg_reference()
    if pg_ref_a is None:
        return None, False
    pg_ref_b = h.open_pg_reference_extra()
    h.check(pg_ref_b is not None, "PG reference observer connection B failed")

    ref_table = f"pg20_ref_t10_{h.server_pid}_{h.pg_port}"
    created = False
    results: dict[str, Any] = {"table": ref_table}
    try:
        for conn in (pg_ref_a, pg_ref_b):
            h.pg_exec_ok(
                conn,
                "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
            )
            iso = h.pg_exec_ok(conn, "SHOW transaction_isolation")["rows_text"][0][0]
            h.check(iso == "read committed", f"PG ref iso mismatch: {iso}")
            h.pg_exec_ok(conn, "SET search_path TO public")

        h.pg_exec_ok(pg_ref_a, f"CREATE TABLE public.{ref_table} (id INT PRIMARY KEY, v INT)")
        created = True
        h.pg_exec_ok(pg_ref_a, f"INSERT INTO public.{ref_table} VALUES (1, 10)")

        ref_init = h.pg_read_ordered_rows(pg_ref_a, f"public.{ref_table}")
        h.check(ref_init["rows_text"] == [["1", "10"]], f"PG ref init rows: {ref_init}")
        ref_table_oid = ref_init["fields"][1]["table"]
        h.check(ref_table_oid > 0, f"PG ref table OID must be > 0: {ref_init['fields']}")

        # Replay COMMIT and ROLLBACK with both Simple and Extended SET LOCAL
        for end_cmd in ("COMMIT", "ROLLBACK"):
            for use_ext in (False, True):
                key = f"{end_cmd.lower()}_{'extended' if use_ext else 'simple'}"
                h.pg_exec_ok(pg_ref_a, "SET search_path TO public")
                h.pg_exec_ok(pg_ref_b, "SET search_path TO public")
                a_before = _assert_pg_search_path_and_read(
                    h, pg_ref_a, "public", "I",
                    table_name=ref_table, expected_table_oid=ref_table_oid, context=f"pg_ref.{key}.a_before",
                )
                b_before = _assert_pg_search_path_and_read(
                    h, pg_ref_b, "public", "I",
                    table_name=ref_table, expected_table_oid=ref_table_oid, context=f"pg_ref.{key}.b_before",
                )
                h.pg_exec_ok(pg_ref_a, "BEGIN")
                if use_ext:
                    set_obs = h.pg_exec_params(pg_ref_a, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}")
                else:
                    set_obs = h.pg_exec_ok(pg_ref_a, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}")
                h.check(set_obs["status"] == PGRES_COMMAND_OK and set_obs["command"] == "SET", f"PG ref {key} SET LOCAL: {set_obs}")
                a_during = _assert_pg_search_path_and_read(
                    h, pg_ref_a, LOCAL_TARGET_PATH, "T",
                    table_name=ref_table, expected_table_oid=ref_table_oid, context=f"pg_ref.{key}.a_during",
                )
                b_during = _assert_pg_search_path_and_read(
                    h, pg_ref_b, "public", "I",
                    table_name=ref_table, expected_table_oid=ref_table_oid, context=f"pg_ref.{key}.b_during",
                )
                end_obs = h.pg_exec_ok(pg_ref_a, end_cmd)
                h.check(end_obs["status"] == PGRES_COMMAND_OK and end_obs["command"] == end_cmd, f"PG ref {key} {end_cmd}: {end_obs}")
                a_after = _assert_pg_search_path_and_read(
                    h, pg_ref_a, "public", "I",
                    table_name=ref_table, expected_table_oid=ref_table_oid, context=f"pg_ref.{key}.a_after",
                )
                b_after = _assert_pg_search_path_and_read(
                    h, pg_ref_b, "public", "I",
                    table_name=ref_table, expected_table_oid=ref_table_oid, context=f"pg_ref.{key}.b_after",
                )
                results[key] = {
                    "set_command": set_obs["command"],
                    "end_command": end_obs["command"],
                    "a_before": a_before,
                    "b_before": b_before,
                    "a_during": a_during,
                    "b_during": b_during,
                    "a_after": a_after,
                    "b_after": b_after,
                }

        # Replay outside-tx libpq Simple + Extended
        h.pg_exec_ok(pg_ref_a, "SET search_path TO public")
        out_simple = h.pg_exec_ok(pg_ref_a, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}")
        h.check(out_simple["status"] == PGRES_COMMAND_OK and out_simple["command"] == "SET", f"PG ref out_simple: {out_simple}")
        a_out_simple = _assert_pg_search_path_and_read(
            h, pg_ref_a, "public", "I",
            table_name=ref_table, expected_table_oid=ref_table_oid, context="pg_ref.outside_simple",
        )
        out_ext = h.pg_exec_params(pg_ref_a, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}")
        h.check(out_ext["status"] == PGRES_COMMAND_OK and out_ext["command"] == "SET", f"PG ref out_ext: {out_ext}")
        a_out_ext = _assert_pg_search_path_and_read(
            h, pg_ref_a, "public", "I",
            table_name=ref_table, expected_table_oid=ref_table_oid, context="pg_ref.outside_ext",
        )
        results["outside_tx_libpq"] = {
            "simple_command": out_simple["command"],
            "extended_command": out_ext["command"],
            "after_simple": a_out_simple,
            "after_extended": a_out_ext,
        }

        # Replay outside-tx raw PG wire 3.0 & 3.2 directly against PG reference
        wire_results: dict[str, Any] = {}
        endpoint = _parse_pg_dsn_endpoint(os.environ.get("PG18_REFERENCE_DSN", ""))
        if endpoint is not None:
            r_host, r_port, r_user, r_db = endpoint
            for proto_ver, label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
                ref_wire = RawPgWire(r_host, r_port, timeout=15.0)
                try:
                    ref_wire.send_startup(proto_ver, [("user", r_user), ("database", r_db)])
                    startup_msgs = ref_wire.read_until_ready()
                    if startup_msgs and startup_msgs[-1] == (b"Z", b"I"):
                        wire_results[label] = _probe_wire_outside_tx_notice(
                            h, ref_wire, label, context=f"pg_ref.wire_{label}"
                        )
                        try:
                            ref_wire.send_msg(b"X", b"")
                        except OSError:
                            pass
                    else:
                        wire_results[label] = {"skipped": "non_trust_auth_required"}
                finally:
                    ref_wire.close()
        results["outside_tx_wire"] = wire_results

        exact_pg = h.mark_pg_reference_replayed("t10_pg_reference_replay")
        results["server_version_num"] = h.reference_info.get("pg", {}).get("server_version_num", "")
        results["exact_target_180006"] = exact_pg
        h.record_stage(
            "t10_reference",
            "pg_set_local_dual_conn_and_wire_replay",
            "pg",
            results,
            capability=CAPABILITY,
        )
        return results, exact_pg
    finally:
        for conn in (pg_ref_a, pg_ref_b):
            if conn is not None:
                try:
                    if h.pg_tx_status(conn) in ("T", "E"):
                        h.pg_exec_ok(conn, "ROLLBACK")
                    h.pg_exec_ok(conn, "RESET search_path")
                except Exception as err:
                    h.cleanup_errors.append(f"t10_pg_ref_reset: {redact_text(str(err))}")
        if created:
            try:
                h.pg_exec_ok(pg_ref_a, f"DROP TABLE IF EXISTS public.{ref_table}")
                chk = h.pg_exec_ok(
                    pg_ref_a,
                    f"SELECT tablename FROM pg_tables WHERE schemaname = 'public' AND tablename = '{ref_table}'",
                )
                if chk["rows_text"]:
                    h.cleanup_errors.append(f"pg_ref table still exists: {ref_table}")
            except Exception as err:
                h.cleanup_errors.append(f"t10_pg_ref_drop: {redact_text(str(err))}")
        if pg_ref_b is not None:
            h.close_pg(pg_ref_b)
        h.close_pg(pg_ref_a)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay MySQL @@sql_mode toggle, behavior query, COM_QUERY, and COM_STMT on real MySQL 8."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None
    ref_db = f"pg20_ref_t10_{h.server_pid}_{h.mysql_port}"
    created = False
    base_sql_mode: str | None = None
    try:
        h.mysql_ok(my_ref, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.mysql_ok(my_ref, "SET autocommit = 1")
        iso = h.mysql_ok(my_ref, "SELECT @@transaction_isolation, @@autocommit")
        h.check(iso["rows"] == [["READ-COMMITTED", "1"]], f"MySQL ref iso: {iso}")

        h.mysql_ok(my_ref, f"CREATE DATABASE `{ref_db}`")
        created = True
        h.mysql_ok(my_ref, f"CREATE TABLE `{ref_db}`.t (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref, f"INSERT INTO `{ref_db}`.t VALUES (1, 10)")

        base_sql_mode = h.mysql_ok(my_ref, "SELECT @@sql_mode")["rows"][0][0] or ""
        toggled_mode, base_pipe, toggled_pipe = _compute_toggled_sql_mode(base_sql_mode)

        before = _assert_mysql_state(
            h, my_ref, base_sql_mode, base_pipe, db_d=ref_db, context="mysql_ref.before"
        )
        h.mysql_ok(my_ref, f"SET SESSION sql_mode = '{toggled_mode}'")
        mutated = _assert_mysql_state(
            h, my_ref, toggled_mode, toggled_pipe, db_d=ref_db, context="mysql_ref.toggled"
        )
        h.mysql_ok(my_ref, f"SET SESSION sql_mode = '{base_sql_mode}'")
        restored = _assert_mysql_state(
            h, my_ref, base_sql_mode, base_pipe, db_d=ref_db, context="mysql_ref.restored"
        )

        h.mark_mysql_reference_replayed("t10_mysql_reference_replay")
        results = {
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "ref_db": ref_db,
            "base_sql_mode": base_sql_mode,
            "toggled_sql_mode": toggled_mode,
            "before": before,
            "mutated": mutated,
            "restored": restored,
        }
        h.record_stage(
            "t10_reference",
            "mysql_sql_mode_and_read_replay",
            "mysql",
            results,
            capability=CAPABILITY,
        )
        return results
    finally:
        if base_sql_mode is not None:
            try:
                h.mysql_ok(my_ref, f"SET SESSION sql_mode = '{base_sql_mode}'")
            except Exception as err:
                h.cleanup_errors.append(f"t10_mysql_ref_restore_mode: {redact_text(str(err))}")
        if created:
            try:
                h.mysql_ok(my_ref, f"DROP DATABASE IF EXISTS `{ref_db}`")
                chk = h.mysql_ok(
                    my_ref,
                    "SELECT SCHEMA_NAME FROM information_schema.schemata "
                    f"WHERE SCHEMA_NAME = '{ref_db}'",
                )
                if chk["rows"]:
                    h.cleanup_errors.append(f"mysql_ref db still exists: {ref_db}")
            except Exception as err:
                h.cleanup_errors.append(f"t10_mysql_ref_drop: {redact_text(str(err))}")
        h.close_mysql(my_ref)


def _compare_pg_obs_with_ref(
    h: CoexistHarness,
    local_obs: dict[str, Any],
    ref_obs: dict[str, Any],
    label: str,
) -> dict[str, Any]:
    h.check(
        local_obs["tx_status"] == ref_obs["tx_status"],
        f"PG ref tx_status diff ({label}): local={local_obs['tx_status']} ref={ref_obs['tx_status']}",
    )
    h.check(
        local_obs["show_search_path"]["value"] == ref_obs["show_search_path"]["value"],
        f"PG ref SHOW search_path diff ({label}): {local_obs['show_search_path']} vs {ref_obs['show_search_path']}",
    )
    h.check(
        local_obs["current_setting"]["value"] == ref_obs["current_setting"]["value"],
        f"PG ref current_setting diff ({label}): {local_obs['current_setting']} vs {ref_obs['current_setting']}",
    )
    h.check(
        local_obs["current_schema"]["value"] == ref_obs["current_schema"]["value"],
        f"PG ref current_schema diff ({label}): {local_obs['current_schema']} vs {ref_obs['current_schema']}",
    )

    name_deltas: list[dict[str, Any]] = []
    for field_key in ("show_search_path", "current_setting", "current_schema"):
        lf = local_obs[field_key]["field"]
        rf = ref_obs[field_key]["field"]
        for k in ("oid", "size", "mod", "format", "table", "attribute"):
            h.check(
                lf[k] == rf[k],
                f"PG ref {field_key}.{k} diff ({label}): local={lf} vs ref={rf}",
            )
        if lf["name"] != rf["name"]:
            name_deltas.append({"field": field_key, "local_name": lf["name"], "ref_name": rf["name"]})

    for val_key in ("val_simple", "val_params_text", "val_params_binary"):
        lf = local_obs[val_key]["field"]
        rf = ref_obs[val_key]["field"]
        for k in ("name", "oid", "size", "mod", "format", "attribute"):
            h.check(
                lf[k] == rf[k],
                f"PG ref {val_key}.{k} diff ({label}): local={lf} vs ref={rf}",
            )
        h.check(lf["table"] > 0 and rf["table"] > 0, f"PG ref {val_key}.table > 0 ({label})")
    h.check(
        local_obs["val_params_binary"]["rows_hex"] == ref_obs["val_params_binary"]["rows_hex"],
        f"PG ref binary payload diff ({label})",
    )
    return {
        "compared": True,
        "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
        "exact_target_180006": h.reference_info.get("pg", {}).get("server_version_num") == "180006",
        "core_match": True,
        "expr_col_name_deltas": name_deltas,
    }


def _compare_mysql_obs_with_ref(
    h: CoexistHarness,
    local_my: dict[str, Any],
    ref_my: dict[str, Any],
    label: str,
) -> dict[str, Any]:
    h.check(
        local_my["pipe_eval"]["value"] == ref_my["pipe_eval"]["value"],
        f"MySQL ref pipe_eval diff ({label}): local={local_my['pipe_eval']} ref={ref_my['pipe_eval']}",
    )
    deltas: dict[str, dict[str, Any]] = {}
    for sub in ("plain_d", "prepared_d"):
        lc = local_my[sub]["column"]
        rc = ref_my[sub]["column"]
        for k in ("catalog", "table", "org_table", "name", "org_name", "type_code", "charset", "decimals"):
            h.check(
                lc[k] == rc[k],
                f"MySQL ref {sub}.{k} diff ({label}): local={lc} ref={rc}",
            )
        sub_delta = {k: {"local": lc[k], "ref": rc[k]} for k in ("length", "flags") if lc[k] != rc[k]}
        if sub_delta:
            deltas[sub] = sub_delta
    return {
        "compared": True,
        "version": h.reference_info.get("mysql", {}).get("version", ""),
        "core_match": True,
        "metadata_deltas": deltas,
    }


def _compare_wire_notice_with_ref(
    h: CoexistHarness,
    local_wire: dict[str, Any],
    pg_ref: dict[str, Any] | None,
    label: str,
) -> dict[str, Any]:
    if pg_ref is None:
        return {"compared": False, "reason": "pg_reference_missing"}
    ref_wire = pg_ref.get("outside_tx_wire", {}).get(label)
    if not ref_wire or "skipped" in ref_wire:
        return {"compared": False, "reason": str(ref_wire or "pg_ref_wire_missing")}
    msg_deltas: dict[str, Any] = {}
    for path_key in ("simple", "extended"):
        loc_p = local_wire[path_key]
        ref_p = ref_wire[path_key]
        h.check(loc_p["commands"] == ref_p["commands"], f"wire {label}.{path_key} cmd diff: {loc_p} vs {ref_p}")
        h.check(loc_p["ready_state"] == ref_p["ready_state"], f"wire {label}.{path_key} ready diff")
        h.check(loc_p["show_search_path"] == ref_p["show_search_path"], f"wire {label}.{path_key} search_path diff")
        h.check(loc_p["current_schema"] == ref_p["current_schema"], f"wire {label}.{path_key} current_schema diff")
        loc_n = next(n for n in loc_p["notices"] if n.get("C") == "25P01")
        ref_n = next(n for n in ref_p["notices"] if n.get("C") == "25P01")
        h.check(loc_n.get("C") == ref_n.get("C") == "25P01", f"wire {label}.{path_key} SQLSTATE diff")
        h.check(
            (loc_n.get("V") or loc_n.get("S")) == (ref_n.get("V") or ref_n.get("S")) == "WARNING",
            f"wire {label}.{path_key} severity diff: {loc_n} vs {ref_n}",
        )
        if loc_n.get("M") != ref_n.get("M"):
            msg_deltas[path_key] = {"local": loc_n.get("M"), "ref": ref_n.get("M")}
    return {
        "compared": True,
        "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
        "exact_target_180006": h.reference_info.get("pg", {}).get("server_version_num") == "180006",
        "core_match": True,
        "notice_message_deltas": msg_deltas,
    }


def _safe_restore_sessions(
    h: CoexistHarness,
    case_id: str,
    pg_a: Any,
    pg_b: Any,
    my_m: MysqlWireClient,
    base_sql_mode: str,
    *,
    had_error: bool,
) -> None:
    """Record pre-restore values on failure, then rollback & restore all session defaults."""
    pre_restore: dict[str, Any] = {}
    if had_error:
        for label, conn in (("pg_a", pg_a), ("pg_b", pg_b)):
            try:
                tx = h.pg_tx_status(conn)
                sp = None
                if tx != "E":
                    sp = h.pg_exec(conn, "SHOW search_path").get("rows_text")
                pre_restore[label] = {"tx_status": tx, "search_path": sp}
            except Exception as err:
                pre_restore[label] = {"inspect_error": redact_text(str(err))}
        try:
            pre_restore["mysql_sql_mode"] = my_m.query("SELECT @@sql_mode").get("rows")
        except Exception as err:
            pre_restore["mysql_sql_mode"] = {"inspect_error": redact_text(str(err))}
        h.record_stage(case_id, "failure_pre_restore_snapshot", "dual", pre_restore, capability=CAPABILITY)

    for label, conn in (("pg_a", pg_a), ("pg_b", pg_b)):
        try:
            if h.pg_tx_status(conn) in ("T", "E"):
                h.pg_exec_ok(conn, "ROLLBACK")
            h.pg_exec_ok(conn, "SET search_path TO public")
            if h.pg_exec_ok(conn, "SHOW search_path")["rows_text"] != [["public"]]:
                h.cleanup_errors.append(f"{case_id}: {label} search_path restore mismatch")
        except Exception as err:
            h.cleanup_errors.append(f"{case_id} {label} restore: {redact_text(str(err))}")
    try:
        h.mysql_ok(my_m, f"SET SESSION sql_mode = '{base_sql_mode}'")
        cur_m = h.mysql_ok(my_m, "SELECT @@sql_mode")["rows"][0][0] or ""
        if _sql_mode_tokens(cur_m) != _sql_mode_tokens(base_sql_mode):
            h.cleanup_errors.append(f"{case_id}: mysql sql_mode restore mismatch")
    except Exception as err:
        h.cleanup_errors.append(f"{case_id} mysql restore: {redact_text(str(err))}")


def _run_tx_lifecycle(
    h: CoexistHarness,
    mode_name: str,
    pg_a: Any,
    pg_b: Any,
    my_m: MysqlWireClient,
    table_oid: int,
    a_val_stmt: str,
    a_sp_stmt: str,
    b_val_stmt: str,
    b_sp_stmt: str,
    base_sql_mode: str,
    base_pipe_eval: str,
    end_cmd: str,
    use_extended_set_local: bool,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    proto_tag = "extended" if use_extended_set_local else "simple"
    ref_key = f"{end_cmd.lower()}_{proto_tag}"
    case_id = f"t10_set_local_{ref_key}_{mode_name}"
    failed = True
    try:
        h.pg_exec_ok(pg_a, "SET search_path TO public")
        h.pg_exec_ok(pg_b, "SET search_path TO public")
        a_before = _assert_pg_search_path_and_read(
            h, pg_a, "public", "I",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.before.a",
        )
        b_before = _assert_pg_search_path_and_read(
            h, pg_b, "public", "I",
            expected_table_oid=table_oid, val_stmt=b_val_stmt, sp_stmt=b_sp_stmt,
            context=f"{case_id}.before.b",
        )
        m_before = _assert_mysql_state(
            h, my_m, base_sql_mode, base_pipe_eval, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.before.m",
        )
        h.record_stage(
            case_id, "before_tx", "dual",
            {"pg_a": a_before, "pg_b": b_before, "mysql": m_before},
            capability=CAPABILITY,
        )

        # A->M->A interleaving: A enters tx and applies SET LOCAL; M reads; A re-reads; B reads.
        beg_obs = h.pg_exec_ok(pg_a, "BEGIN")
        h.check(beg_obs["status"] == PGRES_COMMAND_OK and beg_obs["command"] == "BEGIN", f"{case_id} BEGIN: {beg_obs}")
        h.check(h.pg_tx_status(pg_a) == "T", f"{case_id} tx_status after BEGIN")
        if use_extended_set_local:
            set_obs = h.pg_exec_params(pg_a, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}")
        else:
            set_obs = h.pg_exec_ok(pg_a, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}")
        h.check(
            set_obs["status"] == PGRES_COMMAND_OK and set_obs["command"] == "SET",
            f"{case_id} SET LOCAL: {set_obs}",
        )

        a_during_1 = _assert_pg_search_path_and_read(
            h, pg_a, LOCAL_TARGET_PATH, "T",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.during_a1",
        )
        m_during = _assert_mysql_state(
            h, my_m, base_sql_mode, base_pipe_eval, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.during_m",
        )
        a_during_2 = _assert_pg_search_path_and_read(
            h, pg_a, LOCAL_TARGET_PATH, "T",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.during_a2",
        )
        b_during = _assert_pg_search_path_and_read(
            h, pg_b, "public", "I",
            expected_table_oid=table_oid, val_stmt=b_val_stmt, sp_stmt=b_sp_stmt,
            context=f"{case_id}.during_b",
        )
        h.record_stage(
            case_id, "in_tx_a_to_m_to_a_and_b_isolated", "dual",
            {
                "set_local_command": set_obs["command"],
                "pg_a_first": a_during_1,
                "mysql_mid": m_during,
                "pg_a_second": a_during_2,
                "pg_b_observer": b_during,
            },
            capability=CAPABILITY,
        )

        end_obs = h.pg_exec_ok(pg_a, end_cmd)
        h.check(
            end_obs["status"] == PGRES_COMMAND_OK and end_obs["command"] == end_cmd,
            f"{case_id} {end_cmd}: {end_obs}",
        )

        a_after = _assert_pg_search_path_and_read(
            h, pg_a, "public", "I",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.after.a",
        )
        b_after = _assert_pg_search_path_and_read(
            h, pg_b, "public", "I",
            expected_table_oid=table_oid, val_stmt=b_val_stmt, sp_stmt=b_sp_stmt,
            context=f"{case_id}.after.b",
        )
        m_after = _assert_mysql_state(
            h, my_m, base_sql_mode, base_pipe_eval, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.after.m",
        )
        h.record_stage(
            case_id, f"after_{end_cmd.lower()}_reverted", "dual",
            {"end_command": end_obs["command"], "pg_a": a_after, "pg_b": b_after, "mysql": m_after},
            capability=CAPABILITY,
        )

        diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
        if pg_ref is not None and ref_key in pg_ref:
            ref_p = pg_ref[ref_key]
            h.check(set_obs["command"] == ref_p["set_command"], f"{case_id} ref set_command diff")
            h.check(end_obs["command"] == ref_p["end_command"], f"{case_id} ref end_command diff")
            diff["pg"] = {
                "a_during": _compare_pg_obs_with_ref(h, a_during_1, ref_p["a_during"], f"{case_id}.a_during"),
                "b_during": _compare_pg_obs_with_ref(h, b_during, ref_p["b_during"], f"{case_id}.b_during"),
                "a_after": _compare_pg_obs_with_ref(h, a_after, ref_p["a_after"], f"{case_id}.a_after"),
            }
        if my_ref is not None:
            diff["mysql"] = _compare_mysql_obs_with_ref(h, m_after, my_ref["before"], f"{case_id}.mysql")

        h.record_case(
            case_id,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "end_cmd": end_cmd,
                "set_local_mode": proto_tag,
                "set_local_command": set_obs["command"],
                "end_command": end_obs["command"],
                "before": {"pg_a": a_before, "pg_b": b_before, "mysql": m_before},
                "during": {
                    "pg_a_first": a_during_1,
                    "mysql": m_during,
                    "pg_a_second": a_during_2,
                    "pg_b": b_during,
                },
                "after": {"pg_a": a_after, "pg_b": b_after, "mysql": m_after},
                "reference_diff": diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        failed = False
        return case_id
    finally:
        _safe_restore_sessions(h, case_id, pg_a, pg_b, my_m, base_sql_mode, had_error=failed)


def _run_m_to_a_to_m_interleave(
    h: CoexistHarness,
    mode_name: str,
    pg_a: Any,
    pg_b: Any,
    my_m: MysqlWireClient,
    table_oid: int,
    a_val_stmt: str,
    a_sp_stmt: str,
    b_val_stmt: str,
    b_sp_stmt: str,
    base_sql_mode: str,
    base_pipe_eval: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    """M->A->M alternation: mutate only MySQL sql_mode first, verify PG A/B unaffected;
    then mutate only PG A via BEGIN + SET LOCAL + COMMIT while MySQL keeps toggled sql_mode;
    finally restore MySQL sql_mode and verify both sides return cleanly to baseline."""
    case_id = f"t10_interleave_m_to_a_to_m_{mode_name}"
    toggled_mode, _, toggled_pipe = _compute_toggled_sql_mode(base_sql_mode)
    failed = True
    try:
        h.pg_exec_ok(pg_a, "SET search_path TO public")
        h.pg_exec_ok(pg_b, "SET search_path TO public")

        # Step 1: Only M mutates @@sql_mode (toggle PIPES_AS_CONCAT)
        h.mysql_ok(my_m, f"SET SESSION sql_mode = '{toggled_mode}'")
        m_toggled_1 = _assert_mysql_state(
            h, my_m, toggled_mode, toggled_pipe, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.step1_m_toggled",
        )
        # Step 2: A and B remain completely unaffected
        a_iso = _assert_pg_search_path_and_read(
            h, pg_a, "public", "I",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.step2_a_iso",
        )
        b_iso = _assert_pg_search_path_and_read(
            h, pg_b, "public", "I",
            expected_table_oid=table_oid, val_stmt=b_val_stmt, sp_stmt=b_sp_stmt,
            context=f"{case_id}.step2_b_iso",
        )
        # Step 3: M re-confirms toggled sql_mode & behavior (M->A->M)
        m_toggled_2 = _assert_mysql_state(
            h, my_m, toggled_mode, toggled_pipe, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.step3_m_recheck",
        )
        h.record_stage(
            case_id, "m_mutated_then_a_b_isolated_then_m", "dual",
            {"mysql_1": m_toggled_1, "pg_a": a_iso, "pg_b": b_iso, "mysql_2": m_toggled_2},
            capability=CAPABILITY,
        )

        # Step 4: While M holds toggled sql_mode, only A runs BEGIN + SET LOCAL search_path
        h.pg_exec_ok(pg_a, "BEGIN")
        set_obs = h.pg_exec_ok(pg_a, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}")
        h.check(set_obs["status"] == PGRES_COMMAND_OK and set_obs["command"] == "SET", f"{case_id} SET LOCAL: {set_obs}")
        a_in_tx = _assert_pg_search_path_and_read(
            h, pg_a, LOCAL_TARGET_PATH, "T",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.step4_a_in_tx",
        )
        b_still_pub = _assert_pg_search_path_and_read(
            h, pg_b, "public", "I",
            expected_table_oid=table_oid, val_stmt=b_val_stmt, sp_stmt=b_sp_stmt,
            context=f"{case_id}.step4_b_pub",
        )
        m_still_toggled = _assert_mysql_state(
            h, my_m, toggled_mode, toggled_pipe, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.step4_m_still_toggled",
        )

        # Step 5: A COMMIT reverts A only; M still keeps toggled sql_mode
        commit_obs = h.pg_exec_ok(pg_a, "COMMIT")
        h.check(commit_obs["status"] == PGRES_COMMAND_OK and commit_obs["command"] == "COMMIT", f"{case_id} COMMIT: {commit_obs}")
        a_reverted = _assert_pg_search_path_and_read(
            h, pg_a, "public", "I",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.step5_a_reverted",
        )
        m_after_commit = _assert_mysql_state(
            h, my_m, toggled_mode, toggled_pipe, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.step5_m_after_commit",
        )
        h.record_stage(
            case_id, "a_set_local_and_commit_under_toggled_m", "dual",
            {
                "pg_a_in_tx": a_in_tx,
                "pg_b": b_still_pub,
                "mysql_during": m_still_toggled,
                "pg_a_reverted": a_reverted,
                "mysql_after_commit": m_after_commit,
            },
            capability=CAPABILITY,
        )

        # Step 6: M restores baseline sql_mode; A and B stay public
        h.mysql_ok(my_m, f"SET SESSION sql_mode = '{base_sql_mode}'")
        m_restored = _assert_mysql_state(
            h, my_m, base_sql_mode, base_pipe_eval, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.step6_m_restored",
        )
        a_final = _assert_pg_search_path_and_read(
            h, pg_a, "public", "I",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.step6_a_final",
        )
        h.record_stage(
            case_id, "m_restored_and_a_verified", "dual",
            {"mysql_restored": m_restored, "pg_a_final": a_final},
            capability=CAPABILITY,
        )

        diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
        if pg_ref is not None and "commit_simple" in pg_ref:
            diff["pg"] = {
                "a_in_tx": _compare_pg_obs_with_ref(h, a_in_tx, pg_ref["commit_simple"]["a_during"], f"{case_id}.pg_in_tx"),
                "a_reverted": _compare_pg_obs_with_ref(h, a_reverted, pg_ref["commit_simple"]["a_after"], f"{case_id}.pg_reverted"),
            }
        if my_ref is not None:
            diff["mysql"] = {
                "mutated": _compare_mysql_obs_with_ref(h, m_toggled_1, my_ref["mutated"], f"{case_id}.my_mutated"),
                "restored": _compare_mysql_obs_with_ref(h, m_restored, my_ref["restored"], f"{case_id}.my_restored"),
            }

        h.record_case(
            case_id,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "base_sql_mode": base_sql_mode,
                "toggled_sql_mode": toggled_mode,
                "mysql_toggled_1": m_toggled_1,
                "pg_a_isolated": a_iso,
                "pg_b_isolated": b_iso,
                "mysql_toggled_2": m_toggled_2,
                "pg_a_in_tx": a_in_tx,
                "pg_a_reverted": a_reverted,
                "mysql_restored": m_restored,
                "reference_diff": diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        failed = False
        return case_id
    finally:
        _safe_restore_sessions(h, case_id, pg_a, pg_b, my_m, base_sql_mode, had_error=failed)


def _run_outside_tx_libpq(
    h: CoexistHarness,
    mode_name: str,
    pg_a: Any,
    pg_b: Any,
    my_m: MysqlWireClient,
    table_oid: int,
    a_val_stmt: str,
    a_sp_stmt: str,
    b_val_stmt: str,
    b_sp_stmt: str,
    base_sql_mode: str,
    base_pipe_eval: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    case_id = f"t10_outside_tx_libpq_{mode_name}"
    failed = True
    try:
        h.pg_exec_ok(pg_a, "SET search_path TO public")
        h.pg_exec_ok(pg_b, "SET search_path TO public")
        h.check(h.pg_tx_status(pg_a) == "I", f"{case_id} initial tx_status")

        # 1. Outside-tx Simple SET LOCAL
        set_simple = h.pg_exec_ok(pg_a, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}")
        h.check(
            set_simple["status"] == PGRES_COMMAND_OK and set_simple["command"] == "SET",
            f"{case_id} simple SET LOCAL: {set_simple}",
        )
        a_after_simple = _assert_pg_search_path_and_read(
            h, pg_a, "public", "I",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.after_simple.a",
        )
        b_after_simple = _assert_pg_search_path_and_read(
            h, pg_b, "public", "I",
            expected_table_oid=table_oid, val_stmt=b_val_stmt, sp_stmt=b_sp_stmt,
            context=f"{case_id}.after_simple.b",
        )
        m_after_simple = _assert_mysql_state(
            h, my_m, base_sql_mode, base_pipe_eval, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.after_simple.m",
        )
        h.record_stage(
            case_id, "outside_tx_simple_no_persist", "dual",
            {"command": set_simple["command"], "pg_a": a_after_simple, "pg_b": b_after_simple, "mysql": m_after_simple},
            capability=CAPABILITY,
        )

        # 2. Outside-tx Extended PQexecParams SET LOCAL
        set_ext = h.pg_exec_params(pg_a, f"SET LOCAL search_path TO {LOCAL_TARGET_PATH}")
        h.check(
            set_ext["status"] == PGRES_COMMAND_OK and set_ext["command"] == "SET",
            f"{case_id} ext SET LOCAL: {set_ext}",
        )
        a_after_ext = _assert_pg_search_path_and_read(
            h, pg_a, "public", "I",
            expected_table_oid=table_oid, val_stmt=a_val_stmt, sp_stmt=a_sp_stmt,
            context=f"{case_id}.after_ext.a",
        )
        m_after_ext = _assert_mysql_state(
            h, my_m, base_sql_mode, base_pipe_eval, db_d=h.db_d, db_e=h.db_e,
            context=f"{case_id}.after_ext.m",
        )
        h.record_stage(
            case_id, "outside_tx_extended_no_persist", "dual",
            {"command": set_ext["command"], "pg_a": a_after_ext, "mysql": m_after_ext},
            capability=CAPABILITY,
        )

        diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
        if pg_ref is not None and "outside_tx_libpq" in pg_ref:
            ref_out = pg_ref["outside_tx_libpq"]
            h.check(set_simple["command"] == ref_out["simple_command"], f"{case_id} ref simple_cmd diff")
            h.check(set_ext["command"] == ref_out["extended_command"], f"{case_id} ref ext_cmd diff")
            diff["pg"] = {
                "after_simple": _compare_pg_obs_with_ref(h, a_after_simple, ref_out["after_simple"], f"{case_id}.simple"),
                "after_extended": _compare_pg_obs_with_ref(h, a_after_ext, ref_out["after_extended"], f"{case_id}.ext"),
            }
        if my_ref is not None:
            diff["mysql"] = _compare_mysql_obs_with_ref(h, m_after_ext, my_ref["before"], f"{case_id}.mysql")

        h.record_case(
            case_id,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "simple_command": set_simple["command"],
                "extended_command": set_ext["command"],
                "after_simple": {"pg_a": a_after_simple, "pg_b": b_after_simple, "mysql": m_after_simple},
                "after_extended": {"pg_a": a_after_ext, "mysql": m_after_ext},
                "reference_diff": diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        failed = False
        return case_id
    finally:
        _safe_restore_sessions(h, case_id, pg_a, pg_b, my_m, base_sql_mode, had_error=failed)


def _run_outside_tx_wire_notice(
    h: CoexistHarness,
    version: int,
    label: str,
    my_m: MysqlWireClient,
    base_sql_mode: str,
    base_pipe_eval: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    case_id = f"t10_outside_tx_wire_notice_{label}"
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    pg_b = h.open_pg(dbname=h.db_d)
    try:
        h.pg_exec_ok(pg_b, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.pg_exec_ok(pg_b, "SET search_path TO public")
        wire_obs = _probe_wire_outside_tx_notice(h, wire, label, context=case_id)
        b_after = _assert_pg_search_path_and_read(h, pg_b, "public", "I", context=f"{case_id}.pg_b")
        m_after = _assert_mysql_state(
            h, my_m, base_sql_mode, base_pipe_eval, db_d=h.db_d, db_e=h.db_e, context=f"{case_id}.mysql"
        )
        h.record_stage(
            case_id, "outside_tx_wire_25P01_and_isolation", "dual",
            {"wire": wire_obs, "pg_b": b_after, "mysql": m_after},
            capability=CAPABILITY,
        )

        pg_wire_diff = _compare_wire_notice_with_ref(h, wire_obs, pg_ref, label)
        my_diff: Any = "missing"
        if my_ref is not None:
            my_diff = _compare_mysql_obs_with_ref(h, m_after, my_ref["before"], f"{case_id}.mysql")

        h.record_case(
            case_id,
            {
                "wire": wire_obs,
                "pg_b": b_after,
                "mysql": m_after,
                "reference_diff": {"pg": pg_wire_diff, "mysql": my_diff},
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed and bool(pg_wire_diff.get("compared")),
            exact_reference_replayed=both_refs_exact and bool(pg_wire_diff.get("compared")),
        )
        return case_id
    finally:
        h.close_pg(pg_b)
        h.close_pg_wire(wire, graceful=True)


def _verify_independent_final_state(h: CoexistHarness) -> dict[str, Any]:
    """Open fresh independent PG & MySQL connections to confirm clean post-run state."""
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql(database=h.db_d)
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        cur_schema = h.pg_exec_ok(pg_obs, "SELECT current_schema()")["rows_text"][0][0]
        show_sp = h.pg_exec_ok(pg_obs, "SHOW search_path")["rows_text"][0][0]
        h.check(cur_schema == "public", f"fresh PG current_schema mismatch: {cur_schema}")
        h.check("pg_catalog" not in show_sp, f"fresh PG search_path leaked pg_catalog: {show_sp}")
        pg_rows = h.pg_read_ordered_rows(pg_obs, "public.t")
        my_d_rows = _assert_mysql_ordered_t(h, my_obs, h.db_d, "10", context="final_indep.d")
        my_e_rows = _assert_mysql_ordered_t(h, my_obs, h.db_e, "90", context="final_indep.e")
        h.check(pg_rows["rows_text"] == [["1", "10"]], f"fresh PG public.t mismatch: {pg_rows}")
        return {
            "pg_backend_pid": h.pq.backend_pid(pg_obs),
            "mysql_connection_id": my_obs.connection_id,
            "pg_fresh_search_path": show_sp,
            "pg_fresh_current_schema": cur_schema,
            "pg_d_ordered": pg_rows,
            "mysql_d_ordered": my_d_rows,
            "mysql_e_ordered": my_e_rows,
        }
    finally:
        h.close_pg(pg_obs)
        h.close_mysql(my_obs)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_10_set_local",
        pg_port,
        mysql_port,
        db_d,
        db_e,
        evidence_dir,
        server_pid,
    ) as h:
        pg_ref_results, pg_ref_exact = _replay_pg_reference(h)
        my_ref_results = _replay_mysql_reference(h)
        both_refs_replayed = (pg_ref_results is not None) and (my_ref_results is not None)
        both_refs_exact = pg_ref_exact and (my_ref_results is not None)

        _collect_wire_describe_evidence(h)

        business_case_ids: list[str] = []
        my_m = h.open_mysql(database=db_d)
        base_sql_mode = h.mysql_ok(my_m, "SELECT @@sql_mode")["rows"][0][0] or ""
        _, base_pipe_eval, _ = _compute_toggled_sql_mode(base_sql_mode)

        try:
            for mode_name, extra_params in h.protocol_modes():
                mode_slug = mode_name.replace(".", "_")
                pg_a = h.open_pg(dbname=db_d, extra_params=extra_params)
                pg_b = h.open_pg(dbname=db_d, extra_params=extra_params)
                a_val_stmt = f"t10_a_val_{mode_slug}"
                a_sp_stmt = f"t10_a_sp_{mode_slug}"
                b_val_stmt = f"t10_b_val_{mode_slug}"
                b_sp_stmt = f"t10_b_sp_{mode_slug}"
                try:
                    h.configure_rc_isolation(pg_a, my_m)
                    h.pg_exec_ok(pg_b, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                    h.check(
                        h.pg_exec_ok(pg_b, "SHOW transaction_isolation")["rows_text"] == [["read committed"]],
                        f"PG B isolation ({mode_name})",
                    )
                    h.reset_business_rows(my_m, d_val=10, e_val=90)
                    table_oid, identity = _verify_mapping_and_identity(h, pg_a, pg_b, my_m, mode_name)
                    h.record_stage(
                        f"t10_session_init_{mode_name}",
                        "init_and_bidirectional_mapping",
                        "dual",
                        identity,
                        capability=CAPABILITY,
                    )

                    # Prepare & Describe reused statements on both PG A and PG B
                    for conn, v_name, s_name in (
                        (pg_a, a_val_stmt, a_sp_stmt),
                        (pg_b, b_val_stmt, b_sp_stmt),
                    ):
                        h.check(
                            h.pg_prepare(conn, v_name, "SELECT v FROM t WHERE id = $1::int4", [OID_INT4])["status"]
                            == PGRES_COMMAND_OK,
                            f"prepare {v_name}",
                        )
                        desc_v = h.pg_describe_prepared(conn, v_name)
                        h.check(
                            desc_v["status"] == PGRES_COMMAND_OK
                            and len(desc_v["fields"]) == 1
                            and desc_v["fields"][0]["oid"] == OID_INT4
                            and desc_v["fields"][0]["table"] == table_oid
                            and desc_v["fields"][0]["attribute"] == 2,
                            f"describe {v_name}: {desc_v}",
                        )
                        h.check(
                            h.pg_prepare(conn, s_name, "SELECT current_setting('search_path')")["status"]
                            == PGRES_COMMAND_OK,
                            f"prepare {s_name}",
                        )
                        desc_s = h.pg_describe_prepared(conn, s_name)
                        h.check(
                            desc_s["status"] == PGRES_COMMAND_OK
                            and len(desc_s["fields"]) == 1
                            and desc_s["fields"][0]["oid"] == OID_TEXT,
                            f"describe {s_name}: {desc_s}",
                        )

                    for end_cmd, use_ext in (
                        ("COMMIT", False),
                        ("ROLLBACK", False),
                        ("COMMIT", True),
                        ("ROLLBACK", True),
                    ):
                        cid = _run_tx_lifecycle(
                            h, mode_name, pg_a, pg_b, my_m, table_oid,
                            a_val_stmt, a_sp_stmt, b_val_stmt, b_sp_stmt,
                            base_sql_mode, base_pipe_eval, end_cmd, use_ext,
                            pg_ref_results, my_ref_results,
                            both_refs_replayed, both_refs_exact,
                        )
                        business_case_ids.append(cid)

                    business_case_ids.append(
                        _run_m_to_a_to_m_interleave(
                            h, mode_name, pg_a, pg_b, my_m, table_oid,
                            a_val_stmt, a_sp_stmt, b_val_stmt, b_sp_stmt,
                            base_sql_mode, base_pipe_eval,
                            pg_ref_results, my_ref_results,
                            both_refs_replayed, both_refs_exact,
                        )
                    )

                    business_case_ids.append(
                        _run_outside_tx_libpq(
                            h, mode_name, pg_a, pg_b, my_m, table_oid,
                            a_val_stmt, a_sp_stmt, b_val_stmt, b_sp_stmt,
                            base_sql_mode, base_pipe_eval,
                            pg_ref_results, my_ref_results,
                            both_refs_replayed, both_refs_exact,
                        )
                    )
                finally:
                    for conn, stmts in (
                        (pg_a, (a_val_stmt, a_sp_stmt)),
                        (pg_b, (b_val_stmt, b_sp_stmt)),
                    ):
                        try:
                            if h.pg_tx_status(conn) in ("T", "E"):
                                h.pg_exec_ok(conn, "ROLLBACK")
                            for s in stmts:
                                h.pg_exec(conn, f"DEALLOCATE {s}")
                            h.pg_exec_ok(conn, "RESET search_path")
                        except Exception as err:
                            h.cleanup_errors.append(f"t10_mode_cleanup({mode_name}): {redact_text(str(err))}")
                    h.close_pg(pg_b)
                    h.close_pg(pg_a)

            # Raw wire verification of NoticeResponse 25P01 (Simple & Extended) on both 3.0 and 3.2.
            for proto_ver, label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
                business_case_ids.append(
                    _run_outside_tx_wire_notice(
                        h, proto_ver, label, my_m, base_sql_mode, base_pipe_eval,
                        pg_ref_results, my_ref_results,
                        both_refs_replayed, both_refs_exact,
                    )
                )
        finally:
            try:
                h.mysql_ok(my_m, f"SET SESSION sql_mode = '{base_sql_mode}'")
                h.reset_business_rows(my_m, d_val=10, e_val=90)
            except Exception as err:
                h.cleanup_errors.append(f"t10_final_reset: {redact_text(str(err))}")
            h.close_mysql(my_m)

        final_indep = _verify_independent_final_state(h)
        h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "t10_post_run_cleanup_verification",
            final_indep,
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )


if __name__ == "__main__":
    main()
