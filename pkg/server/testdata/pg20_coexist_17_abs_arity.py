# Copyright 2026 AsterSQL.
"""Task 17: ABS arity error isolation, exact protocol stage capture, and cross-entry recovery.

Verifies `FUNC-ID-ABS` arity error isolation across PostgreSQL and MySQL on the same AsterSQL
Server with 4-endpoint differential calibration (local PG, ref PG, local MySQL, ref MySQL):
- PG arity errors (`SELECT abs() AS v`, `SELECT pg_catalog.abs() AS v`,
  `SELECT abs(1::int4, 2::int4) AS v`,
  `SELECT pg_catalog.abs(CAST(1 AS integer), CAST(2 AS integer)) AS v`,
  `SELECT abs($1::int4, $2::int4) AS v`,
  `SELECT pg_catalog.abs(CAST($1 AS bigint), CAST($2 AS bigint)) AS v`) across Simple Q,
  `PQprepare`, `PQexecParams` (text & binary), explicit `BEGIN`/`ROLLBACK` (`T -> E -> 25P02 -> I`),
  and `RawPgWire` (`3.0` & `3.2`). Strictly locks rejection at `simple_analyze` /
  `extended_parse_analyze` with SQLSTATE `42883`, zero fields/rows, and exact `[E, Z]` framing
  (no `1`/`2`/`t`/`T`/`D`/`C` pseudo-success frames).
- MySQL arity errors (`SELECT ABS() AS v`, `SELECT ABS(1, 2) AS v`, `SELECT ABS(?, ?) AS v`,
  `SELECT ABS(CAST(? AS SIGNED), CAST(? AS SIGNED)) AS v`) across `COM_QUERY`,
  `COM_STMT_PREPARE`, and explicit `BEGIN`/`ROLLBACK`. Strictly locks prepared rejection at
  `com_stmt_prepare` (matching MySQL 8.0 reference — never deferred to execute) with
  `error_code = 1582`, SQLSTATE `42000`, and zero columns/rows.
- Anti-false-positive verification: proves valid single-argument `-7 -> 7` works BEFORE and
  AFTER every error on the same connection (constants + pre-prepared statement rebind
  `(-7, NULL, -7)` + `WHERE 1=0` zero-row description) and on the peer entry DURING every error,
  excluding missing-factory, syntax-error (`42601`/`1064`), or network/transport failures.
- Bidirectional interleaving (`P -> M -> P` and `M -> P -> M`) across libpq `default`/`3.0`/`3.2`
  with full PG `int4` (`23/4/-1`), PG `int8` (`20/8/-1`), and MySQL signed `BIGINT` (`8`,
  no `UNSIGNED`, `charset=63`, `decimals=0`, warnings audited) metadata verification.
- Independent post-run cleanup verification confirming `D.t = [(1, 10)]`, `E.t = [(1, 90)]`,
  session snapshots unchanged, and zero cleanup errors.
"""
from __future__ import annotations

import json
from pathlib import Path
import signal
import struct
import sys
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg20_coexist_common import (  # noqa: E402
    ABS_PG_INT4_SPEC,
    ABS_PG_INT8_SPEC,
    CONNECTION_OK,
    MYSQL_TYPE_LONGLONG,
    OID_INT4,
    OID_INT8,
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
    MysqlWireClient,
    abs_assert_mysql_column,
    abs_assert_mysql_error_no_result,
    abs_assert_pg_error_no_result,
    abs_assert_pg_field,
    abs_compare_four_endpoints,
    abs_compare_mysql_column_with_ref,
    abs_compare_pg_field_with_ref,
    abs_pg_encode_param,
    abs_pg_expected_cell,
    build_bind,
    build_close,
    build_describe,
    build_execute,
    build_parse,
    parse_coexist_args,
    parse_data_row,
    parse_error_fields,
    parse_param_desc,
    parse_row_desc,
)

CAPABILITY = "FUNC-ID-ABS.arity_error_isolation"
CONTROL_VAL = -7
CONTROL_EXPECTED = "7"
REBIND_SEQUENCE: tuple[int | None, ...] = (-7, None, -7)
PG_SPECS: tuple[dict[str, Any], ...] = (ABS_PG_INT4_SPEC, ABS_PG_INT8_SPEC)
PG_STYLES: tuple[str, ...] = ("unqualified", "pg_catalog_cast")

PG_ARITY_SIMPLE_CASES: tuple[tuple[str, str], ...] = (
    ("zero_unqualified", "SELECT abs() AS v"),
    ("zero_pg_catalog", "SELECT pg_catalog.abs() AS v"),
    ("two_unqualified", "SELECT abs(1::int4, 2::int4) AS v"),
    ("two_pg_catalog_cast", "SELECT pg_catalog.abs(CAST(1 AS integer), CAST(2 AS integer)) AS v"),
)

PG_ARITY_PARAM_CASES: tuple[tuple[str, str, list[int], list[str]], ...] = (
    ("param_two_int4", "SELECT abs($1::int4, $2::int4) AS v", [OID_INT4, OID_INT4], ["1", "2"]),
    (
        "param_two_int8_cast",
        "SELECT pg_catalog.abs(CAST($1 AS bigint), CAST($2 AS bigint)) AS v",
        [OID_INT8, OID_INT8],
        ["1", "2"],
    ),
)

MYSQL_ARITY_QUERY_CASES: tuple[tuple[str, str], ...] = (
    ("zero_args", "SELECT ABS() AS v"),
    ("two_const_args", "SELECT ABS(1, 2) AS v"),
)

MYSQL_ARITY_PREPARE_CASES: tuple[tuple[str, str], ...] = (
    ("zero_args", "SELECT ABS() AS v"),
    ("two_const_args", "SELECT ABS(1, 2) AS v"),
    ("two_param_args", "SELECT ABS(?, ?) AS v"),
    ("two_cast_param_args", "SELECT ABS(CAST(? AS SIGNED), CAST(? AS SIGNED)) AS v"),
)


def _pg_valid_literal_sql(
    style: str, spec: dict[str, Any], val: int | None, zero_row: bool = False
) -> str:
    suffix = " WHERE 1=0" if zero_row else ""
    if val is None:
        if style == "unqualified":
            return f"SELECT abs(NULL::{spec['type_name']}) AS v{suffix}"
        return f"SELECT pg_catalog.abs(CAST(NULL AS {spec['sql_type']})) AS v{suffix}"
    if style == "unqualified":
        return f"SELECT abs(({val})::{spec['type_name']}) AS v{suffix}"
    return f"SELECT pg_catalog.abs(CAST(({val}) AS {spec['sql_type']})) AS v{suffix}"


def _pg_valid_param_sql(style: str, spec: dict[str, Any], zero_row: bool = False) -> str:
    suffix = " WHERE 1=0" if zero_row else ""
    if style == "unqualified":
        return f"SELECT abs($1::{spec['type_name']}) AS v{suffix}"
    return f"SELECT pg_catalog.abs(CAST($1 AS {spec['sql_type']})) AS v{suffix}"


def _capture_snapshot_and_mapping(
    h: CoexistHarness, pg_conn: Any, mysql_conn: MysqlWireClient
) -> dict[str, Any]:
    pg_ctx = h.capture_pg_session_context(pg_conn)
    my_ctx = h.capture_mysql_session_context(mysql_conn)

    h.check(pg_ctx["db"] == h.db_d, f"PG db mismatch: {pg_ctx}")
    h.check(pg_ctx["current_database"] == h.db_d, f"PG current_database mismatch: {pg_ctx}")
    h.check(pg_ctx["current_schema"] == "public", f"PG current_schema mismatch: {pg_ctx}")
    h.check(pg_ctx["tx_status"] == "I", f"PG initial tx_status: {pg_ctx}")
    h.check(pg_ctx["transaction_isolation"] == "read committed", f"PG iso: {pg_ctx}")
    h.check(my_ctx["transaction_isolation"] == "READ-COMMITTED", f"MySQL iso: {my_ctx}")
    h.check(my_ctx["autocommit"] == "1", f"MySQL autocommit: {my_ctx}")

    pg_d = h.pg_read_ordered_rows(pg_conn, "public.t")
    my_d = h.mysql_read_ordered_rows(mysql_conn, h.db_d, "t")
    my_e = h.mysql_read_ordered_rows(mysql_conn, h.db_e, "t")
    my_cat = h.mysql_ok(
        mysql_conn,
        "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
        f"WHERE TABLE_SCHEMA IN ('{h.db_d}', '{h.db_e}') AND TABLE_NAME = 't' "
        "ORDER BY TABLE_SCHEMA",
    )

    h.check(pg_d["rows_text"] == [["1", "10"]], f"PG public.t init: {pg_d}")
    h.check(my_d["rows"] == [["1", "10"]], f"MySQL D.t init: {my_d}")
    h.check(my_e["rows"] == [["1", "90"]], f"MySQL E.t sentinel: {my_e}")
    h.check(
        my_cat["rows"] == sorted([[h.db_d, "t"], [h.db_e, "t"]]),
        f"MySQL catalog mapping: {my_cat}",
    )

    return {
        "pg_session": pg_ctx,
        "mysql_session": my_ctx,
        "pg_d_rows": pg_d["rows_text"],
        "mysql_d_rows": my_d["rows"],
        "mysql_e_rows": my_e["rows"],
        "catalog_rows": my_cat["rows"],
    }


def _verify_independent_clean_state(h: CoexistHarness) -> dict[str, Any]:
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql(database=h.db_d)
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        pg_d = h.pg_read_ordered_rows(pg_obs, "public.t")
        my_d = h.mysql_read_ordered_rows(my_obs, h.db_d, "t")
        my_e = h.mysql_read_ordered_rows(my_obs, h.db_e, "t")
        h.check(pg_d["rows_text"] == [["1", "10"]], f"independent PG D.t: {pg_d}")
        h.check(my_d["rows"] == [["1", "10"]], f"independent MySQL D.t: {my_d}")
        h.check(my_e["rows"] == [["1", "90"]], f"independent MySQL E.t: {my_e}")
        h.check(
            h.pg_tx_status(pg_obs) == "I",
            f"independent PG tx_status: {h.pg_tx_status(pg_obs)}",
        )
        h.check(my_obs.ping()["ok"], "independent MySQL ping failed")
        return {
            "pg_backend_pid": h.pq.backend_pid(pg_obs),
            "mysql_connection_id": my_obs.connection_id,
            "pg_d_ordered": pg_d,
            "mysql_d_ordered": my_d,
            "mysql_e_ordered": my_e,
        }
    finally:
        h.close_pg(pg_obs)
        h.close_mysql(my_obs)


def _assert_pg_arity_error(
    h: CoexistHarness,
    pg_conn: Any,
    obs: dict[str, Any],
    *,
    stage: str,
    expected_tx_status: str,
    context: str,
) -> dict[str, Any]:
    """Assert PG 42883 arity error with zero fields/rows and anti-false-positive checks."""
    h.check(
        h.pq.status(pg_conn) == CONNECTION_OK,
        f"[{context}] PG connection dropped on arity error (false positive network error)",
    )
    info = abs_assert_pg_error_no_result(
        h,
        obs,
        "42883",
        actual_tx_status=h.pg_tx_status(pg_conn),
        expected_tx_status=expected_tx_status,
        context=context,
    )
    msg_low = info["message"].lower()
    h.check(
        info["sqlstate"] != "42601",
        f"[{context}] got syntax error 42601 instead of arity/signature 42883: {info}",
    )
    h.check(
        "abs" in msg_low and "does not exist" in msg_low,
        f"[{context}] PG 42883 message does not describe missing abs overload (possible false positive): {info}",
    )
    h.check(
        "syntax error" not in msg_low and "connection" not in msg_low and "factory" not in msg_low,
        f"[{context}] PG error message looks like parser/network/factory failure: {info}",
    )
    info["stage"] = stage
    return info


def _assert_mysql_arity_error(
    h: CoexistHarness,
    res: dict[str, Any],
    *,
    stage: str,
    context: str,
) -> dict[str, Any]:
    """Assert MySQL 1582/42000 arity error with zero columns/rows and anti-false-positive checks."""
    info = abs_assert_mysql_error_no_result(h, res, 1582, "42000", context=context)
    msg_low = info["message"].lower()
    h.check(
        info["error_code"] not in (1064, 1305),
        f"[{context}] got syntax(1064) or unknown-function(1305) error instead of arity 1582: {info}",
    )
    h.check(
        "incorrect parameter count" in msg_low and "abs" in msg_low,
        f"[{context}] MySQL 1582 message does not describe ABS arity failure: {info}",
    )
    info["stage"] = stage
    return info


def _assert_mysql_prepare_arity_error(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    sql: str,
    *,
    context: str,
) -> dict[str, Any]:
    """Strictly require MySQL COM_STMT_PREPARE to reject invalid ABS arity at prepare stage."""
    prep = mysql_conn.stmt_prepare(sql)
    if prep["ok"]:
        stmt_id = prep["stmt_id"]
        try:
            mysql_conn.stmt_close(stmt_id)
        finally:
            h.check(
                False,
                f"[{context}] MySQL COM_STMT_PREPARE unexpectedly succeeded for {sql!r} "
                f"(must reject at com_stmt_prepare matching MySQL 8 reference, not defer to execute): {prep}",
            )
    return _assert_mysql_arity_error(h, prep, stage="com_stmt_prepare", context=context)


def _assert_pg_valid_control(
    h: CoexistHarness,
    pg_conn: Any,
    stmt_names: dict[str, str],
    context: str,
    *,
    include_null_and_zero: bool = True,
) -> dict[str, Any]:
    """Run valid single-arg PG ABS (-7 -> 7) across int4/int8, styles, constants, prepared rebind, NULL & zero-row."""
    out: dict[str, Any] = {"signatures": {}}
    for spec in PG_SPECS:
        tname = spec["type_name"]
        oid = spec["oid"]
        exp_7_t = abs_pg_expected_cell(tname, CONTROL_VAL, 0)
        exp_7_b = abs_pg_expected_cell(tname, CONTROL_VAL, 1)
        for style in PG_STYLES:
            key = f"{tname}:{style}"
            # 1. Constant Simple query (-7 -> 7)
            s_obs = h.pg_exec_ok(pg_conn, _pg_valid_literal_sql(style, spec, CONTROL_VAL))
            h.check(
                s_obs["status"] == PGRES_TUPLES_OK and s_obs["rows_text"] == [[exp_7_t]],
                f"[{context}.{key}] simple -7 rows: {s_obs}",
            )
            f_simple = abs_assert_pg_field(
                h, s_obs["fields"][0], tname, expected_format=0, context=f"{context}.{key}.simple"
            )

            # 2. PQexecParams text & binary (-7 -> 7)
            p_sql = _pg_valid_param_sql(style, spec)
            ep_t = h.pg_exec_params(
                pg_conn,
                p_sql,
                param_types=[oid],
                param_values=[abs_pg_encode_param(tname, CONTROL_VAL, 0)],
                param_formats=[0],
                result_format=0,
            )
            h.check(
                ep_t["status"] == PGRES_TUPLES_OK and ep_t["rows_text"] == [[exp_7_t]],
                f"[{context}.{key}] exec_params text -7: {ep_t}",
            )
            f_ep_t = abs_assert_pg_field(
                h, ep_t["fields"][0], tname, expected_format=0, context=f"{context}.{key}.ep_text"
            )

            ep_b = h.pg_exec_params(
                pg_conn,
                p_sql,
                param_types=[oid],
                param_values=[abs_pg_encode_param(tname, CONTROL_VAL, 1)],
                param_formats=[1],
                result_format=1,
            )
            h.check(
                ep_b["status"] == PGRES_TUPLES_OK and ep_b["rows"] == [[exp_7_b]],
                f"[{context}.{key}] exec_params bin -7: {ep_b}",
            )
            f_ep_b = abs_assert_pg_field(
                h, ep_b["fields"][0], tname, expected_format=1, context=f"{context}.{key}.ep_bin"
            )

            # 3. Rebind pre-prepared statement: (-7 -> NULL -> -7) in both text and binary
            sname = stmt_names[key]
            rebind_fields: dict[str, dict[str, Any]] = {}
            for fmt, flbl in ((0, "text"), (1, "binary")):
                last_field: dict[str, Any] = {}
                for step_idx, bval in enumerate(REBIND_SEQUENCE):
                    obs_p = h.pg_exec_prepared(
                        pg_conn,
                        sname,
                        param_values=[abs_pg_encode_param(tname, bval, fmt)],
                        param_formats=[fmt],
                        result_format=fmt,
                    )
                    h.check(
                        obs_p["status"] == PGRES_TUPLES_OK and len(obs_p["fields"]) == 1,
                        f"[{context}.{key}] prep {flbl} step {step_idx} val={bval}: {obs_p}",
                    )
                    f_p = abs_assert_pg_field(
                        h,
                        obs_p["fields"][0],
                        tname,
                        expected_format=fmt,
                        context=f"{context}.{key}.prep_{flbl}_s{step_idx}",
                    )
                    if bval is None:
                        h.check(
                            obs_p["rows"] == [[None]] and (fmt != 0 or obs_p["rows_text"] == [[None]]),
                            f"[{context}.{key}] prep {flbl} NULL step {step_idx}: {obs_p}",
                        )
                    else:
                        exp_cell = abs_pg_expected_cell(tname, bval, fmt)
                        got = obs_p["rows_text"] if fmt == 0 else obs_p["rows"]
                        h.check(
                            got == [[exp_cell]],
                            f"[{context}.{key}] prep {flbl} step {step_idx} val={bval}: {obs_p}",
                        )
                    last_field = f_p
                rebind_fields[flbl] = last_field

            sig_entry: dict[str, Any] = {
                "value_text": exp_7_t,
                "value_binary_hex": exp_7_b,
                "simple_field": f_simple,
                "exec_params_text_field": f_ep_t,
                "exec_params_binary_field": f_ep_b,
                "prepared_text_field": rebind_fields["text"],
                "prepared_binary_field": rebind_fields["binary"],
            }

            if include_null_and_zero:
                obs_n = h.pg_exec_ok(pg_conn, _pg_valid_literal_sql(style, spec, None))
                h.check(
                    obs_n["status"] == PGRES_TUPLES_OK and obs_n["rows_text"] == [[None]],
                    f"[{context}.{key}] literal NULL: {obs_n}",
                )
                f_null = abs_assert_pg_field(
                    h, obs_n["fields"][0], tname, expected_format=0, context=f"{context}.{key}.null"
                )
                obs_z = h.pg_exec_ok(
                    pg_conn, _pg_valid_literal_sql(style, spec, CONTROL_VAL, zero_row=True)
                )
                h.check(
                    obs_z["status"] == PGRES_TUPLES_OK
                    and obs_z["rows"] == []
                    and obs_z["rows_text"] == [],
                    f"[{context}.{key}] zero-row WHERE 1=0: {obs_z}",
                )
                f_zero = abs_assert_pg_field(
                    h, obs_z["fields"][0], tname, expected_format=0, context=f"{context}.{key}.zero"
                )
                h.check(
                    f_simple == f_ep_t == rebind_fields["text"] == f_null == f_zero,
                    f"[{context}.{key}] PG field drift across simple/ep/prep/null/zero",
                )
                sig_entry["null_field"] = f_null
                sig_entry["zero_row_field"] = f_zero

            out["signatures"][key] = sig_entry

    h.check(h.pg_tx_status(pg_conn) == "I", f"[{context}] PG tx_status not idle after valid control")
    return out


def _assert_mysql_valid_control(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    stmt_val_id: int,
    stmt_zero_id: int,
    context: str,
    *,
    is_local_tidb: bool = True,
    include_null_and_zero: bool = True,
) -> dict[str, Any]:
    """Run valid single-arg MySQL ABS (-7 -> 7) across COM_QUERY, prepared rebind (-7/NULL/-7), NULL & zero-row."""
    # 1. Ordinary COM_QUERY (-7 -> 7)
    ord_7 = h.mysql_ok(mysql_conn, f"SELECT ABS(CAST({CONTROL_VAL} AS SIGNED)) AS v")
    h.check(
        ord_7["rows"] == [[CONTROL_EXPECTED]] and len(ord_7["columns"]) == 1,
        f"[{context}] MySQL COM_QUERY -7: {ord_7}",
    )
    ord_7_w = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_ord_7 = abs_assert_mysql_column(
        h,
        ord_7["columns"][0],
        warnings=ord_7["warnings"],
        show_warnings_rows=ord_7_w,
        context=f"{context}.com_query_7",
    )

    # 2. Pre-prepared COM_STMT_EXECUTE rebind: (-7 -> NULL -> -7)
    rebind_cols: list[dict[str, Any]] = []
    last_prep_warn = 0
    last_prep_show_warn: list[Any] = []
    for step_idx, bval in enumerate(REBIND_SEQUENCE):
        ex = mysql_conn.stmt_execute(stmt_val_id, [(MYSQL_TYPE_LONGLONG, bval)])
        h.check(ex["ok"] and len(ex["columns"]) == 1, f"[{context}] MySQL prep step {step_idx}: {ex}")
        expected_rows = [[None]] if bval is None else [[str(abs(bval))]]
        h.check(
            ex["rows"] == expected_rows,
            f"[{context}] MySQL prep step {step_idx} val={bval}: expected={expected_rows}, got={ex['rows']}",
        )
        ex_w = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        c_ex = abs_assert_mysql_column(
            h,
            ex["columns"][0],
            warnings=ex["warnings"],
            show_warnings_rows=ex_w,
            allow_tidb_plan_cache_skip_warning=is_local_tidb,
            context=f"{context}.prep_s{step_idx}",
        )
        rebind_cols.append(c_ex)
        last_prep_warn = ex["warnings"]
        last_prep_show_warn = ex_w

    h.check(
        rebind_cols[0] == rebind_cols[1] == rebind_cols[2],
        f"[{context}] MySQL prepared column drifted across (-7, NULL, -7) rebind: {rebind_cols}",
    )

    out: dict[str, Any] = {
        "value": CONTROL_EXPECTED,
        "ordinary_column": c_ord_7,
        "ordinary_warnings": ord_7["warnings"],
        "ordinary_show_warnings": ord_7_w,
        "prepared_column": rebind_cols[-1],
        "prepared_warnings": last_prep_warn,
        "prepared_show_warnings": last_prep_show_warn,
    }

    if include_null_and_zero:
        ord_n = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(NULL AS SIGNED)) AS v")
        h.check(ord_n["rows"] == [[None]] and len(ord_n["columns"]) == 1, f"[{context}] MySQL NULL: {ord_n}")
        ord_n_w = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        c_ord_n = abs_assert_mysql_column(
            h,
            ord_n["columns"][0],
            warnings=ord_n["warnings"],
            show_warnings_rows=ord_n_w,
            context=f"{context}.com_query_null",
        )

        ord_z = h.mysql_ok(
            mysql_conn, f"SELECT ABS(CAST({CONTROL_VAL} AS SIGNED)) AS v WHERE 1=0"
        )
        h.check(ord_z["rows"] == [] and len(ord_z["columns"]) == 1, f"[{context}] MySQL ord zero: {ord_z}")
        ord_z_w = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        c_ord_z = abs_assert_mysql_column(
            h,
            ord_z["columns"][0],
            warnings=ord_z["warnings"],
            show_warnings_rows=ord_z_w,
            context=f"{context}.com_query_zero",
        )

        prep_z = mysql_conn.stmt_execute(stmt_zero_id, [(MYSQL_TYPE_LONGLONG, CONTROL_VAL)])
        h.check(
            prep_z["ok"] and prep_z["rows"] == [] and len(prep_z["columns"]) == 1,
            f"[{context}] MySQL prep zero: {prep_z}",
        )
        prep_z_w = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        c_prep_z = abs_assert_mysql_column(
            h,
            prep_z["columns"][0],
            warnings=prep_z["warnings"],
            show_warnings_rows=prep_z_w,
            allow_tidb_plan_cache_skip_warning=is_local_tidb,
            context=f"{context}.prep_zero",
        )
        h.check(
            c_prep_z == rebind_cols[-1],
            f"[{context}] MySQL prepared zero-row column drifted vs prepared execute",
        )
        out["null_column"] = c_ord_n
        out["zero_row_column"] = c_ord_z
        out["prepared_zero_row_column"] = c_prep_z

    return out


def _compare_pg_error_with_ref(
    h: CoexistHarness,
    local_err: dict[str, Any],
    ref_err: dict[str, Any] | None,
    *,
    label: str,
) -> dict[str, Any]:
    if ref_err is None:
        return {"compared": False, "label": label, "reason": "pg_reference_missing", "local": local_err}
    for key in ("stage", "sqlstate", "field_count", "row_count", "tx_status"):
        h.check(
            local_err[key] == ref_err[key],
            f"PG arity error '{key}' mismatch ({label}): local={local_err[key]!r} ref={ref_err[key]!r}",
        )
    msg_match = local_err["message"] == ref_err["message"]
    return {
        "compared": True,
        "label": label,
        "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
        "exact_stage_sqlstate_match": True,
        "exact_message_match": msg_match,
        "local": local_err,
        "ref": ref_err,
    }


def _compare_mysql_error_with_ref(
    h: CoexistHarness,
    local_err: dict[str, Any],
    ref_err: dict[str, Any] | None,
    *,
    label: str,
) -> dict[str, Any]:
    if ref_err is None:
        return {"compared": False, "label": label, "reason": "mysql_reference_missing", "local": local_err}
    for key in ("stage", "error_code", "sqlstate", "column_count", "row_count"):
        h.check(
            local_err[key] == ref_err[key],
            f"MySQL arity error '{key}' mismatch ({label}): local={local_err[key]!r} ref={ref_err[key]!r}",
        )
    return {
        "compared": True,
        "label": label,
        "version": h.reference_info.get("mysql", {}).get("version", ""),
        "exact_stage_code_sqlstate_match": True,
        "exact_message_match": local_err["message"] == ref_err["message"],
        "local": local_err,
        "ref": ref_err,
    }


def _prepare_pg_valid_stmts(
    h: CoexistHarness, pg_conn: Any, prefix: str
) -> tuple[dict[str, str], dict[str, dict[str, Any]]]:
    stmt_names: dict[str, str] = {}
    describe_fields: dict[str, dict[str, Any]] = {}
    for spec in PG_SPECS:
        tname = spec["type_name"]
        oid = spec["oid"]
        for style in PG_STYLES:
            key = f"{tname}:{style}"
            sname = f"{prefix}_{tname}_{style}"
            p = h.pg_prepare(pg_conn, sname, _pg_valid_param_sql(style, spec), [oid])
            h.check(p["status"] == PGRES_COMMAND_OK, f"PG prepare valid {sname}: {p}")
            d = h.pg_describe_prepared(pg_conn, sname)
            h.check(
                d["status"] == PGRES_COMMAND_OK and len(d["fields"]) == 1,
                f"PG describe valid {sname}: {d}",
            )
            describe_fields[key] = abs_assert_pg_field(
                h, d["fields"][0], tname, expected_format=0, context=f"desc.{sname}"
            )
            stmt_names[key] = sname
    return stmt_names, describe_fields


def _deallocate_pg_stmts(h: CoexistHarness, pg_conn: Any, stmt_names: dict[str, str]) -> None:
    if h.pg_tx_status(pg_conn) in ("T", "E"):
        h.pg_exec(pg_conn, "ROLLBACK")
    for sname in stmt_names.values():
        try:
            obs = h.pg_exec(pg_conn, f"DEALLOCATE {sname}")
            if obs["status"] != PGRES_COMMAND_OK:
                h.cleanup_errors.append(f"deallocate {sname}: {obs}")
        except Exception as err:
            h.cleanup_errors.append(f"deallocate {sname}: {err}")


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay the full PG arity error + explicit TX + valid control matrix on PG18_REFERENCE_DSN."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    stmt_names: dict[str, str] = {}
    try:
        stmt_names, describe_fields = _prepare_pg_valid_stmts(h, pg_ref, "ref_t17_valid")
        valid_before = _assert_pg_valid_control(h, pg_ref, stmt_names, "pg_ref.before")

        simple_errs: dict[str, dict[str, Any]] = {}
        prepare_errs: dict[str, dict[str, Any]] = {}
        exec_params_errs: dict[str, dict[str, Any]] = {}

        for cid, sql in PG_ARITY_SIMPLE_CASES:
            obs_s = h.pg_exec(pg_ref, sql)
            simple_errs[cid] = _assert_pg_arity_error(
                h, pg_ref, obs_s, stage="simple_analyze", expected_tx_status="I", context=f"pg_ref.simple.{cid}"
            )
            obs_p = h.pg_prepare(pg_ref, f"ref_bad_{cid}", sql)
            prepare_errs[cid] = _assert_pg_arity_error(
                h, pg_ref, obs_p, stage="extended_parse_analyze", expected_tx_status="I", context=f"pg_ref.prep.{cid}"
            )

        for cid, sql, ptypes, pvals in PG_ARITY_PARAM_CASES:
            obs_p = h.pg_prepare(pg_ref, f"ref_bad_{cid}", sql, param_types=ptypes)
            prepare_errs[cid] = _assert_pg_arity_error(
                h, pg_ref, obs_p, stage="extended_parse_analyze", expected_tx_status="I", context=f"pg_ref.prep.{cid}"
            )
            obs_ep = h.pg_exec_params(
                pg_ref, sql, param_types=ptypes, param_values=pvals, param_formats=[0, 0], result_format=0
            )
            exec_params_errs[cid] = _assert_pg_arity_error(
                h, pg_ref, obs_ep, stage="extended_parse_analyze", expected_tx_status="I", context=f"pg_ref.ep.{cid}"
            )

        # Explicit BEGIN -> T -> abs() -> E -> 25P02 -> ROLLBACK -> I
        h.pg_exec_ok(pg_ref, "BEGIN")
        h.check(h.pg_tx_status(pg_ref) == "T", "pg_ref BEGIN expected tx T")
        tx_obs = h.pg_exec(pg_ref, "SELECT abs() AS v")
        tx_err = _assert_pg_arity_error(
            h, pg_ref, tx_obs, stage="tx_simple_analyze", expected_tx_status="E", context="pg_ref.tx_arity"
        )
        in_err_obs = h.pg_exec(pg_ref, "SELECT abs((-7)::int4) AS v")
        tx_25p02 = abs_assert_pg_error_no_result(
            h, in_err_obs, "25P02", actual_tx_status=h.pg_tx_status(pg_ref), expected_tx_status="E", context="pg_ref.tx_25p02"
        )
        h.pg_exec_ok(pg_ref, "ROLLBACK")
        h.check(h.pg_tx_status(pg_ref) == "I", "pg_ref ROLLBACK expected tx I")

        valid_after = _assert_pg_valid_control(h, pg_ref, stmt_names, "pg_ref.after")
        h.check(
            valid_before == valid_after,
            f"pg_ref valid control changed after arity errors: before={valid_before} after={valid_after}",
        )

        exact_pg = h.mark_pg_reference_replayed("abs_arity_pg_reference_replay")
        ref_data = {
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": exact_pg,
            "describe": describe_fields,
            "valid": valid_after,
            "simple_errors": simple_errs,
            "prepare_errors": prepare_errs,
            "exec_params_errors": exec_params_errs,
            "tx_error": tx_err,
            "tx_in_error_25p02": tx_25p02,
        }
        h.record_stage(
            "abs_arity_reference",
            "pg_reference_replay",
            "pg",
            {
                "server_version_num": ref_data["server_version_num"],
                "exact_target_180006": exact_pg,
                "simple_errors": simple_errs,
                "prepare_errors": prepare_errs,
                "exec_params_errors": exec_params_errs,
                "tx_error": tx_err,
                "tx_in_error_25p02": tx_25p02,
            },
            capability=CAPABILITY,
        )
        return ref_data, exact_pg
    finally:
        if stmt_names:
            _deallocate_pg_stmts(h, pg_ref, stmt_names)
        h.close_pg(pg_ref)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay the full MySQL arity error + explicit TX + valid control matrix on MYSQL8_REFERENCE."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None

    stmt_val_id: int | None = None
    stmt_zero_id: int | None = None
    try:
        pv = my_ref.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v")
        h.check(pv["ok"] and pv["num_params"] == 1 and pv["num_columns"] == 1, f"mysql_ref prep_v: {pv}")
        stmt_val_id = pv["stmt_id"]
        prep_val_col = abs_assert_mysql_column(h, pv["column_defs"][0], context="mysql_ref.prep_val_desc")

        pz = my_ref.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v WHERE 1=0")
        h.check(pz["ok"] and pz["num_params"] == 1 and pz["num_columns"] == 1, f"mysql_ref prep_z: {pz}")
        stmt_zero_id = pz["stmt_id"]
        prep_zero_col = abs_assert_mysql_column(h, pz["column_defs"][0], context="mysql_ref.prep_zero_desc")

        valid_before = _assert_mysql_valid_control(
            h, my_ref, stmt_val_id, stmt_zero_id, "mysql_ref.before", is_local_tidb=False
        )

        query_errs: dict[str, dict[str, Any]] = {}
        for cid, sql in MYSQL_ARITY_QUERY_CASES:
            res = my_ref.query(sql)
            query_errs[cid] = _assert_mysql_arity_error(
                h, res, stage="com_query", context=f"mysql_ref.query.{cid}"
            )

        prepare_errs: dict[str, dict[str, Any]] = {}
        for cid, sql in MYSQL_ARITY_PREPARE_CASES:
            prepare_errs[cid] = _assert_mysql_prepare_arity_error(
                h, my_ref, sql, context=f"mysql_ref.prepare.{cid}"
            )

        h.mysql_ok(my_ref, "BEGIN")
        tx_res = my_ref.query("SELECT ABS() AS v")
        tx_err = _assert_mysql_arity_error(h, tx_res, stage="tx_com_query", context="mysql_ref.tx_arity")
        h.mysql_ok(my_ref, "ROLLBACK")

        valid_after = _assert_mysql_valid_control(
            h, my_ref, stmt_val_id, stmt_zero_id, "mysql_ref.after", is_local_tidb=False
        )
        h.check(
            valid_before == valid_after,
            f"mysql_ref valid control changed after arity errors: before={valid_before} after={valid_after}",
        )

        h.mark_mysql_reference_replayed("abs_arity_mysql_reference_replay")
        ref_data = {
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "prepare_val_column": prep_val_col,
            "prepare_zero_column": prep_zero_col,
            "valid": valid_after,
            "query_errors": query_errs,
            "prepare_errors": prepare_errs,
            "tx_error": tx_err,
        }
        h.record_stage(
            "abs_arity_reference",
            "mysql_reference_replay",
            "mysql",
            {
                "version": ref_data["version"],
                "prepare_val_column": prep_val_col,
                "prepare_zero_column": prep_zero_col,
                "query_errors": query_errs,
                "prepare_errors": prepare_errs,
                "tx_error": tx_err,
            },
            capability=CAPABILITY,
        )
        return ref_data
    finally:
        if stmt_val_id is not None:
            try:
                my_ref.stmt_close(stmt_val_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref close stmt_val: {err}")
        if stmt_zero_id is not None:
            try:
                my_ref.stmt_close(stmt_zero_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref close stmt_zero: {err}")
        h.close_mysql(my_ref)


def _run_raw_pg_wire_arity(
    h: CoexistHarness,
    version: int,
    label: str,
    pg_ref: dict[str, Any] | None,
) -> dict[str, Any]:
    """Verify RawPgWire 3.0 & 3.2 exact [E, Z] framing on arity errors + full recovery on same wire."""
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    try:
        # 1. Pre-error valid control proves wire and ABS factory are healthy
        wire.send_msg(b"Q", b"SELECT abs((-7)::int4) AS v\x00")
        pre_msgs = wire.read_until_ready()
        h.check([t for t, _ in pre_msgs] == [b"T", b"D", b"C", b"Z"], f"{label} pre tags: {pre_msgs}")
        pre_field = abs_assert_pg_field(
            h, parse_row_desc(pre_msgs[0][1])[0], "int4", expected_format=0, context=f"{label}.pre"
        )
        h.check(parse_data_row(pre_msgs[1][1]) == [b"7"], f"{label} pre row: {pre_msgs}")

        # 2. Simple Q arity errors -> strictly [E, Z('I')], zero T/D/C frames
        simple_records: dict[str, Any] = {}
        for cid, sql in PG_ARITY_SIMPLE_CASES:
            wire.send_msg(b"Q", sql.encode("utf-8") + b"\x00")
            msgs = wire.read_until_ready()
            tags = [t.decode("ascii") for t, _ in msgs]
            h.check(tags == ["E", "Z"], f"{label} simple {cid} expected [E, Z], got {tags}: {msgs}")
            ef = parse_error_fields(msgs[0][1])
            tx = msgs[1][1].decode("ascii")
            h.check(ef.get("C") == "42883" and tx == "I", f"{label} simple {cid} err={ef} tx={tx}")
            h.check(
                "abs" in ef.get("M", "").lower() and "does not exist" in ef.get("M", "").lower(),
                f"{label} simple {cid} message: {ef}",
            )
            simple_records[cid] = {
                "tags": tags,
                "sqlstate": ef.get("C", ""),
                "message": ef.get("M", ""),
                "tx_status": tx,
            }

        # 3. Extended Parse + Describe('S') + Sync arity errors -> strictly [E, Z('I')], no 1/t/T/D/C
        parse_records: dict[str, Any] = {}
        all_parse_cases: list[tuple[str, str, list[int]]] = [
            (cid, sql, []) for cid, sql in PG_ARITY_SIMPLE_CASES
        ] + [(cid, sql, ptypes) for cid, sql, ptypes, _ in PG_ARITY_PARAM_CASES]
        for idx, (cid, sql, ptypes) in enumerate(all_parse_cases):
            sname = f"wbad_{idx}"
            wire.send_msg(b"P", build_parse(sname, sql, ptypes))
            wire.send_msg(b"D", build_describe("S", sname))
            wire.send_msg(b"S", b"")
            msgs = wire.read_until_ready()
            tags = [t.decode("ascii") for t, _ in msgs]
            h.check(
                tags == ["E", "Z"],
                f"{label} parse+describe {cid} must emit strictly [E, Z] without 1/t/T/D/C, got {tags}: {msgs}",
            )
            ef = parse_error_fields(msgs[0][1])
            tx = msgs[1][1].decode("ascii")
            h.check(ef.get("C") == "42883" and tx == "I", f"{label} parse {cid} err={ef} tx={tx}")
            parse_records[cid] = {
                "tags": tags,
                "sqlstate": ef.get("C", ""),
                "message": ef.get("M", ""),
                "tx_status": tx,
            }

        # 4. Explicit BEGIN -> arity error -> [E, Z('E')] -> ROLLBACK -> Z('I')
        wire.send_msg(b"Q", b"BEGIN\x00")
        b_msgs = wire.read_until_ready()
        h.check(b_msgs[-1] == (b"Z", b"T"), f"{label} BEGIN tx status: {b_msgs}")
        wire.send_msg(b"Q", b"SELECT abs() AS v\x00")
        te_msgs = wire.read_until_ready()
        te_tags = [t.decode("ascii") for t, _ in te_msgs]
        h.check(te_tags == ["E", "Z"] and te_msgs[1] == (b"Z", b"E"), f"{label} tx err: {te_msgs}")
        te_ef = parse_error_fields(te_msgs[0][1])
        h.check(te_ef.get("C") == "42883", f"{label} tx err sqlstate: {te_ef}")
        wire.send_msg(b"Q", b"ROLLBACK\x00")
        rb_msgs = wire.read_until_ready()
        h.check(rb_msgs[-1] == (b"Z", b"I"), f"{label} ROLLBACK tx status: {rb_msgs}")

        # 5. Immediate extended recovery on the same wire for int4 & int8 (-7, NULL, WHERE 1=0, text & bin)
        recovery_records: dict[str, Any] = {}
        for spec in PG_SPECS:
            tname = spec["type_name"]
            oid = spec["oid"]
            pack_fmt = spec["pack_fmt"]
            sql = _pg_valid_param_sql("pg_catalog_cast", spec)
            sname = f"wrec_{tname}"
            wire.send_msg(b"P", build_parse(sname, sql, [oid]))
            wire.send_msg(b"D", build_describe("S", sname))
            wire.send_msg(b"S", b"")
            d_msgs = wire.read_until_ready()
            h.check(not any(t == b"E" for t, _ in d_msgs), f"{label} rec {tname} desc: {d_msgs}")
            pdesc = parse_param_desc(next(b for t, b in d_msgs if t == b"t"))
            h.check(pdesc == [oid], f"{label} rec {tname} pdesc: {pdesc}")
            stmt_field = abs_assert_pg_field(
                h, parse_row_desc(next(b for t, b in d_msgs if t == b"T"))[0], tname, expected_format=0, context=f"{label}.rec.{tname}.desc"
            )
            ref_desc = pg_ref["describe"][f"{tname}:pg_catalog_cast"] if pg_ref is not None else None
            stmt_diff = abs_compare_pg_field_with_ref(h, stmt_field, ref_desc, label=f"{label}.rec.{tname}.desc")

            for fmt in (0, 1):
                for val in (CONTROL_VAL, None, CONTROL_VAL):
                    wire.send_msg(
                        b"B",
                        build_bind("", sname, [fmt], [abs_pg_encode_param(tname, val, fmt)], [fmt]),
                    )
                    wire.send_msg(b"D", build_describe("P", ""))
                    wire.send_msg(b"E", build_execute("", 0))
                    wire.send_msg(b"S", b"")
                    e_msgs = wire.read_until_ready()
                    h.check(not any(t == b"E" for t, _ in e_msgs), f"{label} rec {tname} f={fmt} v={val}: {e_msgs}")
                    abs_assert_pg_field(
                        h, parse_row_desc(next(b for t, b in e_msgs if t == b"T"))[0], tname, expected_format=fmt, context=f"{label}.rec.{tname}.f{fmt}"
                    )
                    rows = [parse_data_row(b) for t, b in e_msgs if t == b"D"]
                    expected_raw: bytes | None = (
                        None if val is None else (b"7" if fmt == 0 else struct.pack(pack_fmt, 7))
                    )
                    h.check(rows == [[expected_raw]], f"{label} rec {tname} f={fmt} v={val}: {rows}")

            # Zero-row WHERE 1=0 on wire: RowDescription retained, 0 DataRow frames
            wire.send_msg(b"Q", _pg_valid_literal_sql("pg_catalog_cast", spec, CONTROL_VAL, zero_row=True).encode("utf-8") + b"\x00")
            z_msgs = wire.read_until_ready()
            z_tags = [t.decode("ascii") for t, _ in z_msgs]
            h.check(z_tags == ["T", "C", "Z"], f"{label} rec {tname} zero tags: {z_tags}")
            z_field = abs_assert_pg_field(
                h, parse_row_desc(z_msgs[0][1])[0], tname, expected_format=0, context=f"{label}.rec.{tname}.zero"
            )

            wire.send_msg(b"C", build_close("S", sname))
            wire.send_msg(b"S", b"")
            c_msgs = wire.read_until_ready()
            h.check(not any(t == b"E" for t, _ in c_msgs), f"{label} close {sname}: {c_msgs}")

            recovery_records[tname] = {
                "param_oids": pdesc,
                "stmt_field": stmt_field,
                "stmt_ref_diff": stmt_diff,
                "zero_row_field": z_field,
            }

        return {
            "wire_version": label,
            "pre_control_field": pre_field,
            "simple_errors": simple_records,
            "parse_errors": parse_records,
            "tx_error": {"tags": te_tags, "sqlstate": te_ef.get("C", ""), "tx_status": "E"},
            "recovery": recovery_records,
        }
    finally:
        h.close_pg_wire(wire)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_17_abs_arity", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        mysql_m = h.open_mysql(database=db_d)
        pg_init = h.open_pg(dbname=db_d)
        h.configure_rc_isolation(pg_init, mysql_m)

        before_snap = _capture_snapshot_and_mapping(h, pg_init, mysql_m)
        h.record_case(
            "abs_arity_identity_and_initial_snapshot",
            {
                "server_pid": server_pid,
                "pg_port": pg_port,
                "mysql_port": mysql_port,
                "db_d": db_d,
                "db_e": db_e,
                "snapshot": before_snap,
            },
            category="probe",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )

        # Replay real PG & MySQL references first so every local stage/code/field can be calibrated
        pg_ref, pg_ref_exact = _replay_pg_reference(h)
        my_ref = _replay_mysql_reference(h)
        both_refs_replayed = pg_ref is not None and my_ref is not None
        both_refs_exact = pg_ref_exact and my_ref is not None

        # Pre-prepare valid MySQL control statements (value + zero-row) to test persistence across errors
        prep_m_val = mysql_m.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v")
        h.check(
            prep_m_val["ok"] and prep_m_val["num_params"] == 1 and prep_m_val["num_columns"] == 1,
            f"MySQL prepare valid control failed: {prep_m_val}",
        )
        my_stmt_val_id = prep_m_val["stmt_id"]
        my_prep_val_col = abs_assert_mysql_column(
            h, prep_m_val["column_defs"][0], context="local.mysql.prep_val_desc"
        )
        my_prep_val_diff = abs_compare_mysql_column_with_ref(
            h,
            my_prep_val_col,
            my_ref["prepare_val_column"] if my_ref is not None else None,
            label="local.mysql.prep_val_desc",
        )

        prep_m_zero = mysql_m.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v WHERE 1=0")
        h.check(
            prep_m_zero["ok"] and prep_m_zero["num_params"] == 1 and prep_m_zero["num_columns"] == 1,
            f"MySQL prepare valid zero-row failed: {prep_m_zero}",
        )
        my_stmt_zero_id = prep_m_zero["stmt_id"]
        my_prep_zero_col = abs_assert_mysql_column(
            h, prep_m_zero["column_defs"][0], context="local.mysql.prep_zero_desc"
        )
        my_prep_zero_diff = abs_compare_mysql_column_with_ref(
            h,
            my_prep_zero_col,
            my_ref["prepare_zero_column"] if my_ref is not None else None,
            label="local.mysql.prep_zero_desc",
        )
        h.record_stage(
            "abs_arity_mysql_valid_prepare",
            "prepare_describe",
            "mysql",
            {
                "val_column": my_prep_val_col,
                "val_ref_diff": my_prep_val_diff,
                "zero_column": my_prep_zero_col,
                "zero_ref_diff": my_prep_zero_diff,
            },
            capability=CAPABILITY,
        )

        business_case_ids: list[str] = []
        try:
            for mode_idx, (mode_label, extra_params) in enumerate(h.protocol_modes()):
                pg_conn = h.open_pg(dbname=db_d, extra_params=extra_params)
                h.pg_exec_ok(pg_conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                pg_stmts: dict[str, str] = {}
                try:
                    pg_stmts, pg_desc_fields = _prepare_pg_valid_stmts(
                        h, pg_conn, f"t17_m{mode_idx}_valid"
                    )
                    for key, d_field in pg_desc_fields.items():
                        abs_compare_pg_field_with_ref(
                            h,
                            d_field,
                            pg_ref["describe"][key] if pg_ref is not None else None,
                            label=f"{mode_label}.desc.{key}",
                        )

                    # =========================================================
                    # Case 1: PG Simple + Extended (PQprepare & PQexecParams)
                    #         arity errors with pre/post -7 control & MySQL peer
                    # =========================================================
                    pg_pre_1 = _assert_pg_valid_control(h, pg_conn, pg_stmts, f"{mode_label}.c1.pg_pre")
                    my_pre_1 = _assert_mysql_valid_control(
                        h, mysql_m, my_stmt_val_id, my_stmt_zero_id, f"{mode_label}.c1.my_pre"
                    )

                    pg_simple_diffs: dict[str, Any] = {}
                    pg_prep_diffs: dict[str, Any] = {}
                    pg_ep_diffs: dict[str, Any] = {}

                    for cid, sql in PG_ARITY_SIMPLE_CASES:
                        obs_s = h.pg_exec(pg_conn, sql)
                        err_s = _assert_pg_arity_error(
                            h, pg_conn, obs_s, stage="simple_analyze", expected_tx_status="I", context=f"{mode_label}.c1.simple.{cid}"
                        )
                        pg_simple_diffs[cid] = _compare_pg_error_with_ref(
                            h,
                            err_s,
                            pg_ref["simple_errors"][cid] if pg_ref is not None else None,
                            label=f"{mode_label}.simple.{cid}",
                        )
                        # Peer MySQL succeeds cleanly right after PG error
                        my_peer = _assert_mysql_valid_control(
                            h, mysql_m, my_stmt_val_id, my_stmt_zero_id, f"{mode_label}.c1.peer_after_{cid}", include_null_and_zero=False
                        )
                        h.check(
                            my_peer["ordinary_column"] == my_pre_1["ordinary_column"]
                            and my_peer["prepared_column"] == my_pre_1["prepared_column"],
                            f"{mode_label}.c1 MySQL peer drifted after PG simple {cid}",
                        )

                        # Extended PQprepare must reject at parse_analyze (never defer to execute)
                        bad_sname = f"t17_m{mode_idx}_bad_{cid}"
                        obs_p = h.pg_prepare(pg_conn, bad_sname, sql)
                        h.check(
                            obs_p["status"] == PGRES_FATAL_ERROR,
                            f"{mode_label}.c1 PQprepare {cid} unexpectedly succeeded (must fail at parse/analyze): {obs_p}",
                        )
                        err_p = _assert_pg_arity_error(
                            h, pg_conn, obs_p, stage="extended_parse_analyze", expected_tx_status="I", context=f"{mode_label}.c1.prep.{cid}"
                        )
                        pg_prep_diffs[cid] = _compare_pg_error_with_ref(
                            h,
                            err_p,
                            pg_ref["prepare_errors"][cid] if pg_ref is not None else None,
                            label=f"{mode_label}.prep.{cid}",
                        )

                    for cid, sql, ptypes, pvals in PG_ARITY_PARAM_CASES:
                        bad_sname = f"t17_m{mode_idx}_bad_{cid}"
                        obs_p = h.pg_prepare(pg_conn, bad_sname, sql, param_types=ptypes)
                        h.check(
                            obs_p["status"] == PGRES_FATAL_ERROR,
                            f"{mode_label}.c1 PQprepare {cid} unexpectedly succeeded: {obs_p}",
                        )
                        err_p = _assert_pg_arity_error(
                            h, pg_conn, obs_p, stage="extended_parse_analyze", expected_tx_status="I", context=f"{mode_label}.c1.prep.{cid}"
                        )
                        pg_prep_diffs[cid] = _compare_pg_error_with_ref(
                            h,
                            err_p,
                            pg_ref["prepare_errors"][cid] if pg_ref is not None else None,
                            label=f"{mode_label}.prep.{cid}",
                        )
                        for fmt, flbl in ((0, "text"), (1, "binary")):
                            tname = "int4" if ptypes[0] == OID_INT4 else "int8"
                            enc_vals = [abs_pg_encode_param(tname, int(v), fmt) for v in pvals]
                            obs_ep = h.pg_exec_params(
                                pg_conn,
                                sql,
                                param_types=ptypes,
                                param_values=enc_vals,
                                param_formats=[fmt, fmt],
                                result_format=fmt,
                            )
                            err_ep = _assert_pg_arity_error(
                                h, pg_conn, obs_ep, stage="extended_parse_analyze", expected_tx_status="I", context=f"{mode_label}.c1.ep_{flbl}.{cid}"
                            )
                            if fmt == 0:
                                pg_ep_diffs[cid] = _compare_pg_error_with_ref(
                                    h,
                                    err_ep,
                                    pg_ref["exec_params_errors"][cid] if pg_ref is not None else None,
                                    label=f"{mode_label}.ep.{cid}",
                                )

                    pg_post_1 = _assert_pg_valid_control(h, pg_conn, pg_stmts, f"{mode_label}.c1.pg_post")
                    my_post_1 = _assert_mysql_valid_control(
                        h, mysql_m, my_stmt_val_id, my_stmt_zero_id, f"{mode_label}.c1.my_post"
                    )
                    h.check(pg_pre_1 == pg_post_1, f"{mode_label}.c1 PG control changed after errors")
                    h.check(my_pre_1 == my_post_1, f"{mode_label}.c1 MySQL control changed after errors")

                    c1_four_end = {
                        key: abs_compare_four_endpoints(
                            h,
                            label=f"{mode_label}.c1.{key}",
                            pg_local_field=pg_post_1["signatures"][key]["prepared_binary_field"],
                            pg_ref_field=(
                                pg_ref["valid"]["signatures"][key]["prepared_binary_field"]
                                if pg_ref is not None
                                else None
                            ),
                            mysql_local_col=my_post_1["prepared_column"],
                            mysql_ref_col=my_ref["valid"]["prepared_column"] if my_ref is not None else None,
                            mysql_local_warnings=my_post_1["prepared_warnings"],
                            mysql_ref_warnings=my_ref["valid"]["prepared_warnings"] if my_ref is not None else 0,
                            mysql_local_show_warnings=my_post_1["prepared_show_warnings"],
                            allow_tidb_plan_cache_skip_warning=True,
                            pg_local_value=pg_post_1["signatures"][key]["value_text"],
                            pg_ref_value=(
                                pg_ref["valid"]["signatures"][key]["value_text"]
                                if pg_ref is not None
                                else None
                            ),
                            mysql_local_value=my_post_1["value"],
                            mysql_ref_value=my_ref["valid"]["value"] if my_ref is not None else None,
                        )
                        for key in pg_post_1["signatures"]
                    }

                    c1_id = f"abs_arity_pg_simple_and_extended_{mode_label}"
                    h.record_case(
                        c1_id,
                        {
                            "protocol_mode": mode_label,
                            "pg_simple_diffs": pg_simple_diffs,
                            "pg_prepare_diffs": pg_prep_diffs,
                            "pg_exec_params_diffs": pg_ep_diffs,
                            "four_endpoint_recovery": c1_four_end,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(c1_id)

                    # =========================================================
                    # Case 2: PG explicit transaction BEGIN -> T -> abs() -> E
                    #         -> 25P02 + MySQL peer success -> ROLLBACK -> I -> recover
                    # =========================================================
                    h.pg_exec_ok(pg_conn, "BEGIN")
                    h.check(h.pg_tx_status(pg_conn) == "T", f"{mode_label}.c2 BEGIN tx status")
                    tx_err_obs = h.pg_exec(pg_conn, "SELECT abs() AS v")
                    tx_err_info = _assert_pg_arity_error(
                        h, pg_conn, tx_err_obs, stage="tx_simple_analyze", expected_tx_status="E", context=f"{mode_label}.c2.tx_arity"
                    )
                    tx_err_diff = _compare_pg_error_with_ref(
                        h,
                        tx_err_info,
                        pg_ref["tx_error"] if pg_ref is not None else None,
                        label=f"{mode_label}.c2.tx_arity",
                    )

                    # While PG is in aborted transaction state E, same PG conn rejects with 25P02...
                    aborted_obs = h.pg_exec(pg_conn, "SELECT abs((-7)::int4) AS v")
                    aborted_info = abs_assert_pg_error_no_result(
                        h,
                        aborted_obs,
                        "25P02",
                        actual_tx_status=h.pg_tx_status(pg_conn),
                        expected_tx_status="E",
                        context=f"{mode_label}.c2.pg_in_aborted_tx",
                    )
                    # ...while MySQL peer on the same Server succeeds normally (values + NULL + zero-row)
                    my_during_pg_e = _assert_mysql_valid_control(
                        h, mysql_m, my_stmt_val_id, my_stmt_zero_id, f"{mode_label}.c2.my_during_pg_E"
                    )
                    h.check(my_during_pg_e == my_pre_1, f"{mode_label}.c2 MySQL changed while PG in E")

                    h.pg_exec_ok(pg_conn, "ROLLBACK")
                    h.check(h.pg_tx_status(pg_conn) == "I", f"{mode_label}.c2 ROLLBACK tx status")
                    pg_post_tx = _assert_pg_valid_control(h, pg_conn, pg_stmts, f"{mode_label}.c2.pg_post_tx")
                    h.check(pg_post_tx == pg_pre_1, f"{mode_label}.c2 PG changed after TX rollback recovery")

                    c2_four_end = abs_compare_four_endpoints(
                        h,
                        label=f"{mode_label}.c2.tx_recovery",
                        pg_local_field=pg_post_tx["signatures"]["int8:pg_catalog_cast"]["simple_field"],
                        pg_ref_field=(
                            pg_ref["valid"]["signatures"]["int8:pg_catalog_cast"]["simple_field"]
                            if pg_ref is not None
                            else None
                        ),
                        mysql_local_col=my_during_pg_e["ordinary_column"],
                        mysql_ref_col=my_ref["valid"]["ordinary_column"] if my_ref is not None else None,
                        mysql_local_warnings=my_during_pg_e["ordinary_warnings"],
                        mysql_ref_warnings=my_ref["valid"]["ordinary_warnings"] if my_ref is not None else 0,
                        mysql_local_show_warnings=my_during_pg_e["ordinary_show_warnings"],
                        pg_local_value=pg_post_tx["signatures"]["int8:pg_catalog_cast"]["value_text"],
                        pg_ref_value=(
                            pg_ref["valid"]["signatures"]["int8:pg_catalog_cast"]["value_text"]
                            if pg_ref is not None
                            else None
                        ),
                        mysql_local_value=my_during_pg_e["value"],
                        mysql_ref_value=my_ref["valid"]["value"] if my_ref is not None else None,
                    )

                    c2_id = f"abs_arity_pg_explicit_tx_{mode_label}"
                    h.record_case(
                        c2_id,
                        {
                            "protocol_mode": mode_label,
                            "tx_error_diff": tx_err_diff,
                            "aborted_tx_25p02": aborted_info,
                            "four_endpoint_recovery": c2_four_end,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(c2_id)

                    # =========================================================
                    # Case 3: MySQL COM_QUERY, COM_STMT_PREPARE, and explicit
                    #         BEGIN/ROLLBACK arity errors + PG peer + recovery
                    # =========================================================
                    my_query_diffs: dict[str, Any] = {}
                    for cid, sql in MYSQL_ARITY_QUERY_CASES:
                        res = mysql_m.query(sql)
                        err = _assert_mysql_arity_error(
                            h, res, stage="com_query", context=f"{mode_label}.c3.my_query.{cid}"
                        )
                        my_query_diffs[cid] = _compare_mysql_error_with_ref(
                            h,
                            err,
                            my_ref["query_errors"][cid] if my_ref is not None else None,
                            label=f"{mode_label}.my_query.{cid}",
                        )
                        pg_peer = _assert_pg_valid_control(
                            h, pg_conn, pg_stmts, f"{mode_label}.c3.pg_peer_after_{cid}", include_null_and_zero=False
                        )
                        h.check(
                            pg_peer["signatures"]["int4:unqualified"]["simple_field"]
                            == pg_pre_1["signatures"]["int4:unqualified"]["simple_field"],
                            f"{mode_label}.c3 PG peer drifted after MySQL query {cid}",
                        )

                    my_prep_diffs: dict[str, Any] = {}
                    for cid, sql in MYSQL_ARITY_PREPARE_CASES:
                        err = _assert_mysql_prepare_arity_error(
                            h, mysql_m, sql, context=f"{mode_label}.c3.my_prep.{cid}"
                        )
                        my_prep_diffs[cid] = _compare_mysql_error_with_ref(
                            h,
                            err,
                            my_ref["prepare_errors"][cid] if my_ref is not None else None,
                            label=f"{mode_label}.my_prep.{cid}",
                        )
                        pg_peer = _assert_pg_valid_control(
                            h, pg_conn, pg_stmts, f"{mode_label}.c3.pg_peer_prep_{cid}", include_null_and_zero=False
                        )
                        h.check(
                            pg_peer["signatures"]["int8:pg_catalog_cast"]["prepared_binary_field"]
                            == pg_pre_1["signatures"]["int8:pg_catalog_cast"]["prepared_binary_field"],
                            f"{mode_label}.c3 PG peer drifted after MySQL prepare {cid}",
                        )

                    # MySQL explicit BEGIN -> ABS() error -> PG valid -> ROLLBACK -> MySQL recover
                    h.mysql_ok(mysql_m, "BEGIN")
                    m_tx_res = mysql_m.query("SELECT ABS() AS v")
                    m_tx_err = _assert_mysql_arity_error(
                        h, m_tx_res, stage="tx_com_query", context=f"{mode_label}.c3.my_tx"
                    )
                    m_tx_diff = _compare_mysql_error_with_ref(
                        h,
                        m_tx_err,
                        my_ref["tx_error"] if my_ref is not None else None,
                        label=f"{mode_label}.my_tx",
                    )
                    pg_during_m_tx = _assert_pg_valid_control(
                        h, pg_conn, pg_stmts, f"{mode_label}.c3.pg_during_my_tx"
                    )
                    h.check(pg_during_m_tx == pg_pre_1, f"{mode_label}.c3 PG changed during MySQL TX error")
                    h.mysql_ok(mysql_m, "ROLLBACK")

                    my_post_3 = _assert_mysql_valid_control(
                        h, mysql_m, my_stmt_val_id, my_stmt_zero_id, f"{mode_label}.c3.my_post"
                    )
                    h.check(my_post_3 == my_pre_1, f"{mode_label}.c3 MySQL changed after TX rollback recovery")

                    c3_four_end = abs_compare_four_endpoints(
                        h,
                        label=f"{mode_label}.c3.mysql_recovery",
                        pg_local_field=pg_during_m_tx["signatures"]["int4:pg_catalog_cast"]["simple_field"],
                        pg_ref_field=(
                            pg_ref["valid"]["signatures"]["int4:pg_catalog_cast"]["simple_field"]
                            if pg_ref is not None
                            else None
                        ),
                        mysql_local_col=my_post_3["prepared_column"],
                        mysql_ref_col=my_ref["valid"]["prepared_column"] if my_ref is not None else None,
                        mysql_local_warnings=my_post_3["prepared_warnings"],
                        mysql_ref_warnings=my_ref["valid"]["prepared_warnings"] if my_ref is not None else 0,
                        mysql_local_show_warnings=my_post_3["prepared_show_warnings"],
                        allow_tidb_plan_cache_skip_warning=True,
                        pg_local_value=pg_during_m_tx["signatures"]["int4:pg_catalog_cast"]["value_text"],
                        pg_ref_value=(
                            pg_ref["valid"]["signatures"]["int4:pg_catalog_cast"]["value_text"]
                            if pg_ref is not None
                            else None
                        ),
                        mysql_local_value=my_post_3["value"],
                        mysql_ref_value=my_ref["valid"]["value"] if my_ref is not None else None,
                    )

                    c3_id = f"abs_arity_mysql_query_prepare_tx_{mode_label}"
                    h.record_case(
                        c3_id,
                        {
                            "protocol_mode": mode_label,
                            "mysql_query_diffs": my_query_diffs,
                            "mysql_prepare_diffs": my_prep_diffs,
                            "mysql_tx_diff": m_tx_diff,
                            "four_endpoint_recovery": c3_four_end,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(c3_id)

                    # =========================================================
                    # Case 4: Interleaved P -> M -> P across constants & rebind
                    # =========================================================
                    pmp_rounds: list[dict[str, Any]] = []
                    for rnd in range(2):
                        p_err_sql = "SELECT abs() AS v" if rnd == 0 else "SELECT pg_catalog.abs(CAST(1 AS integer), CAST(2 AS integer)) AS v"
                        p_err_obs = h.pg_exec(pg_conn, p_err_sql)
                        p_err = _assert_pg_arity_error(
                            h, pg_conn, p_err_obs, stage="simple_analyze", expected_tx_status="I", context=f"{mode_label}.pmp.r{rnd}.pg_err"
                        )
                        m_mid = _assert_mysql_valid_control(
                            h, mysql_m, my_stmt_val_id, my_stmt_zero_id, f"{mode_label}.pmp.r{rnd}.my_mid"
                        )
                        p_end = _assert_pg_valid_control(
                            h, pg_conn, pg_stmts, f"{mode_label}.pmp.r{rnd}.pg_end"
                        )
                        h.check(m_mid == my_pre_1, f"{mode_label}.pmp.r{rnd} MySQL drifted")
                        h.check(p_end == pg_pre_1, f"{mode_label}.pmp.r{rnd} PG drifted")
                        pmp_rounds.append(
                            {
                                "round": rnd + 1,
                                "pg_error": p_err,
                                "four_endpoint": abs_compare_four_endpoints(
                                    h,
                                    label=f"{mode_label}.pmp.r{rnd + 1}",
                                    pg_local_field=p_end["signatures"]["int4:unqualified"]["prepared_text_field"],
                                    pg_ref_field=(
                                        pg_ref["valid"]["signatures"]["int4:unqualified"]["prepared_text_field"]
                                        if pg_ref is not None
                                        else None
                                    ),
                                    mysql_local_col=m_mid["ordinary_column"],
                                    mysql_ref_col=my_ref["valid"]["ordinary_column"] if my_ref is not None else None,
                                    mysql_local_warnings=m_mid["ordinary_warnings"],
                                    mysql_ref_warnings=my_ref["valid"]["ordinary_warnings"] if my_ref is not None else 0,
                                    mysql_local_show_warnings=m_mid["ordinary_show_warnings"],
                                    pg_local_value=p_end["signatures"]["int4:unqualified"]["value_text"],
                                    pg_ref_value=(
                                        pg_ref["valid"]["signatures"]["int4:unqualified"]["value_text"]
                                        if pg_ref is not None
                                        else None
                                    ),
                                    mysql_local_value=m_mid["value"],
                                    mysql_ref_value=my_ref["valid"]["value"] if my_ref is not None else None,
                                ),
                            }
                        )

                    c4_id = f"abs_arity_interleave_P_M_P_{mode_label}"
                    h.record_case(
                        c4_id,
                        {"protocol_mode": mode_label, "order": "P->M->P", "rounds": pmp_rounds},
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(c4_id)

                    # =========================================================
                    # Case 5: Reverse Interleaved M -> P -> M across constants & rebind
                    # =========================================================
                    mpm_rounds: list[dict[str, Any]] = []
                    for rnd in range(2):
                        if rnd == 0:
                            m_err = _assert_mysql_arity_error(
                                h, mysql_m.query("SELECT ABS() AS v"), stage="com_query", context=f"{mode_label}.mpm.r0.my_err"
                            )
                        else:
                            m_err = _assert_mysql_prepare_arity_error(
                                h, mysql_m, "SELECT ABS(CAST(? AS SIGNED), CAST(? AS SIGNED)) AS v", context=f"{mode_label}.mpm.r1.my_prep_err"
                            )
                        p_mid = _assert_pg_valid_control(
                            h, pg_conn, pg_stmts, f"{mode_label}.mpm.r{rnd}.pg_mid"
                        )
                        m_end = _assert_mysql_valid_control(
                            h, mysql_m, my_stmt_val_id, my_stmt_zero_id, f"{mode_label}.mpm.r{rnd}.my_end"
                        )
                        h.check(p_mid == pg_pre_1, f"{mode_label}.mpm.r{rnd} PG drifted")
                        h.check(m_end == my_pre_1, f"{mode_label}.mpm.r{rnd} MySQL drifted")
                        mpm_rounds.append(
                            {
                                "round": rnd + 1,
                                "mysql_error": m_err,
                                "four_endpoint": abs_compare_four_endpoints(
                                    h,
                                    label=f"{mode_label}.mpm.r{rnd + 1}",
                                    pg_local_field=p_mid["signatures"]["int8:unqualified"]["prepared_binary_field"],
                                    pg_ref_field=(
                                        pg_ref["valid"]["signatures"]["int8:unqualified"]["prepared_binary_field"]
                                        if pg_ref is not None
                                        else None
                                    ),
                                    mysql_local_col=m_end["prepared_column"],
                                    mysql_ref_col=my_ref["valid"]["prepared_column"] if my_ref is not None else None,
                                    mysql_local_warnings=m_end["prepared_warnings"],
                                    mysql_ref_warnings=my_ref["valid"]["prepared_warnings"] if my_ref is not None else 0,
                                    mysql_local_show_warnings=m_end["prepared_show_warnings"],
                                    allow_tidb_plan_cache_skip_warning=True,
                                    pg_local_value=p_mid["signatures"]["int8:unqualified"]["value_text"],
                                    pg_ref_value=(
                                        pg_ref["valid"]["signatures"]["int8:unqualified"]["value_text"]
                                        if pg_ref is not None
                                        else None
                                    ),
                                    mysql_local_value=m_end["value"],
                                    mysql_ref_value=my_ref["valid"]["value"] if my_ref is not None else None,
                                ),
                            }
                        )

                    c5_id = f"abs_arity_interleave_M_P_M_{mode_label}"
                    h.record_case(
                        c5_id,
                        {"protocol_mode": mode_label, "order": "M->P->M", "rounds": mpm_rounds},
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(c5_id)
                finally:
                    if pg_stmts:
                        _deallocate_pg_stmts(h, pg_conn, pg_stmts)
                    h.close_pg(pg_conn)

            # RawPgWire 3.0 & 3.2 strict wire framing probe
            for wire_ver, wire_lbl in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
                wire_res = _run_raw_pg_wire_arity(h, wire_ver, f"raw_wire_{wire_lbl}", pg_ref)
                h.record_case(
                    f"abs_arity_raw_wire_{wire_lbl}",
                    wire_res,
                    category="probe",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=pg_ref is not None,
                    exact_reference_replayed=pg_ref_exact,
                    cleanup_verified=True,
                )
        finally:
            try:
                mysql_m.stmt_close(my_stmt_val_id)
            except Exception as err:
                h.cleanup_errors.append(f"close my_stmt_val_id: {err}")
            try:
                mysql_m.stmt_close(my_stmt_zero_id)
            except Exception as err:
                h.cleanup_errors.append(f"close my_stmt_zero_id: {err}")

        # Final snapshot & independent observer verification
        after_snap = _capture_snapshot_and_mapping(h, pg_init, mysql_m)
        h.check(
            after_snap["pg_d_rows"] == before_snap["pg_d_rows"] == [["1", "10"]],
            f"PG D.t mutated: before={before_snap['pg_d_rows']} after={after_snap['pg_d_rows']}",
        )
        h.check(
            after_snap["mysql_d_rows"] == before_snap["mysql_d_rows"] == [["1", "10"]],
            f"MySQL D.t mutated: before={before_snap['mysql_d_rows']} after={after_snap['mysql_d_rows']}",
        )
        h.check(
            after_snap["mysql_e_rows"] == before_snap["mysql_e_rows"] == [["1", "90"]],
            f"MySQL E.t sentinel mutated: before={before_snap['mysql_e_rows']} after={after_snap['mysql_e_rows']}",
        )
        h.check(
            after_snap["pg_session"]["search_path"] == before_snap["pg_session"]["search_path"]
            and after_snap["pg_session"]["current_user"] == before_snap["pg_session"]["current_user"]
            and after_snap["mysql_session"]["sql_mode"] == before_snap["mysql_session"]["sql_mode"],
            f"session settings drifted: before={before_snap} after={after_snap}",
        )
        h.check(h.pg_tx_status(pg_init) == "I", f"pg_init tx_status: {h.pg_tx_status(pg_init)}")
        h.check(mysql_m.ping()["ok"], "mysql_m ping failed")

        h.close_pg(pg_init)
        h.close_mysql(mysql_m)

        independent = _verify_independent_clean_state(h)
        h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "abs_arity_cleanup_and_independent_verify",
            {
                "after_snapshot": after_snap,
                "independent_observer": independent,
                "verified_business_cases": business_case_ids,
            },
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
            cleanup_verified=True,
        )

    print(json.dumps({"task_id": "pg20_17_abs_arity", "status": "ok"}))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    main()
