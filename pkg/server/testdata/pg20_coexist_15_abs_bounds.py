# Copyright 2026 AsterSQL.
"""Task 15: ABS integer boundaries, precision, and PG vs MySQL domain differences.

Verifies `FUNC-ID-ABS` integer bounds, exact int64 precision, and cross-dialect domain rules
on the same AsterSQL Server across PostgreSQL and MySQL entries:
- Exact integer boundaries with zero IEEE-754 float53 rounding (decimal & big-endian/little-endian
  wire payloads, no float conversions):
  - PG `int4` (OID 23, size 4, typmod -1, table 0, attribute 0): `±2147483647 -> 2147483647`.
  - PG `int8` (OID 20, size 8, typmod -1, table 0, attribute 0): `±9223372036854775807`,
    `±9007199254740993` (2^53 + 1), and `-2147483648 -> 2147483648` (valid in int8 domain).
  - MySQL `CAST(... AS SIGNED)` (`type_code == 8` / `MYSQL_TYPE_LONGLONG`, signed, `charset == 63`,
    `decimals == 0`): exact outputs for all valid bounds plus `-2147483648 -> 2147483648` across
    `COM_QUERY` and `COM_STMT_PREPARE`/`COM_STMT_EXECUTE` (both `MYSQL_TYPE_LONG` & `MYSQL_TYPE_LONGLONG`).
- Cross-dialect domain difference on `-2147483648` (int4 minimum):
  - PG `int4` constant explicit CAST (`unqualified` & `pg_catalog.abs(CAST(... AS integer))`) AND
    bound parameter (text `"-2147483648"` & binary `struct.pack("!i", -2147483648)` via `PQexecParams`,
    `PQexecPrepared`, and RawPgWire `3.0`/`3.2` verifying `BindComplete` then `Execute` -> `22003`)
    MUST overflow with SQLSTATE `22003` and zero fields/rows.
  - PG `int8` constant CAST and bound parameter (text & binary `!q`) for `-2147483648` MUST succeed
    with `"2147483648"` / `0000000080000000` (proving domain is per-type, not widened on int4).
  - MySQL `SIGNED` constant and prepared binding for `-2147483648` MUST succeed with `"2147483648"`.
- Cross-check on int8 minimum `-9223372036854775808` (deduped with Task 16's full recovery chain):
  - PG `int8` constant & bound (text/binary) -> `22003` with zero fields/rows;
  - MySQL `SIGNED` constant & prepared -> `1690` / `22003` with zero columns/rows.
- Interleaved `P -> M -> P` and reverse `M -> P -> M` orders across libpq `default`/`3.0`/`3.2`,
  rebind cycles on prepared statements, NULL & zero-row (`WHERE 1=0`) description retention,
  immediate post-error recovery (outside tx and PG `BEGIN -> E -> 25P02 -> ROLLBACK -> I` while
  MySQL evaluates `-2147483648` cleanly), full 4-endpoint diff via `pg20_coexist_common.py`, and
  independent post-run clean state verification.
"""
from __future__ import annotations

import json
from pathlib import Path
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
    MYSQL_TYPE_LONG,
    MYSQL_TYPE_LONGLONG,
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
    MysqlWireClient,
    abs_assert_mysql_column,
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

CAPABILITY = "FUNC-ID-ABS.integer_bounds_and_domain_diff"

INT4_MAX = 2147483647
INT4_MIN = -2147483648
INT8_MAX = 9223372036854775807
INT8_MIN = -9223372036854775808
FLOAT53_PREC = 9007199254740993  # 2^53 + 1: distinguishes exact int64 from IEEE-754 double
FLOAT53_ROUNDED = 9007199254740992  # 2^53: erroneous double-rounded value that MUST NOT appear

PG_SPECS: tuple[dict[str, Any], ...] = (ABS_PG_INT4_SPEC, ABS_PG_INT8_SPEC)
PG_STYLES: tuple[str, ...] = ("unqualified", "pg_catalog_cast")

INT4_VALID_BOUNDS: tuple[int, ...] = (INT4_MAX, -INT4_MAX)
INT8_VALID_BOUNDS: tuple[int, ...] = (
    INT8_MAX,
    -INT8_MAX,
    FLOAT53_PREC,
    -FLOAT53_PREC,
    INT4_MIN,  # -2147483648 is valid in PG int8 domain -> +2147483648
)
MYSQL_VALID_BOUNDS: tuple[int, ...] = (
    INT4_MAX,
    -INT4_MAX,
    INT4_MIN,  # -2147483648 is valid in MySQL SIGNED (64-bit) domain -> +2147483648
    INT8_MAX,
    -INT8_MAX,
    FLOAT53_PREC,
    -FLOAT53_PREC,
)
MYSQL_WIRE_BINARY_SAMPLES: tuple[int, ...] = (
    INT4_MAX,
    -INT4_MAX,
    INT4_MIN,
    FLOAT53_PREC,
    -FLOAT53_PREC,
    INT8_MAX,
    -INT8_MAX,
)


def _pg_literal_sql(style: str, spec: dict[str, Any], val: int | None, zero_row: bool = False) -> str:
    suffix = " WHERE 1=0" if zero_row else ""
    if val is None:
        if style == "unqualified":
            return f"SELECT abs(NULL::{spec['type_name']}) AS v{suffix}"
        return f"SELECT pg_catalog.abs(CAST(NULL AS {spec['sql_type']})) AS v{suffix}"
    if style == "unqualified":
        return f"SELECT abs(({val})::{spec['type_name']}) AS v{suffix}"
    return f"SELECT pg_catalog.abs(CAST(({val}) AS {spec['sql_type']})) AS v{suffix}"


def _pg_param_sql(style: str, spec: dict[str, Any], zero_row: bool = False) -> str:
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
        h.check(h.pg_tx_status(pg_obs) == "I", f"independent PG tx_status: {h.pg_tx_status(pg_obs)}")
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


def _assert_not_float53_rounded(
    h: CoexistHarness, val: int, text_cell: str, bin_hex: str | None, ctx: str
) -> None:
    """Explicitly guard 2^53+1 against IEEE-754 double rounding to 2^53."""
    if abs(val) == FLOAT53_PREC:
        h.check(
            text_cell == str(FLOAT53_PREC) and text_cell != str(FLOAT53_ROUNDED),
            f"{ctx}: 2^53+1 was rounded in text output: got={text_cell!r}",
        )
        if bin_hex is not None:
            rounded_hex = struct.pack("!q", FLOAT53_ROUNDED).hex()
            exact_hex = struct.pack("!q", FLOAT53_PREC).hex()
            h.check(
                bin_hex == exact_hex and bin_hex != rounded_hex,
                f"{ctx}: 2^53+1 was rounded in binary output: got={bin_hex!r}",
            )


def _eval_pg_bound_single(
    h: CoexistHarness,
    pg_conn: Any,
    spec: dict[str, Any],
    style: str,
    val: int,
    stmt_name: str,
    context_prefix: str,
) -> dict[str, Any]:
    """Evaluate a valid PG ABS bound across Simple, PQexecParams (text+bin), and PQexecPrepared (text+bin)."""
    tname = spec["type_name"]
    oid = spec["oid"]
    exp_text = abs_pg_expected_cell(tname, val, 0)
    exp_bin = abs_pg_expected_cell(tname, val, 1)
    assert exp_text is not None and exp_bin is not None

    # 1. Explicit CAST constant (Simple)
    simple_sql = _pg_literal_sql(style, spec, val)
    obs_s = h.pg_exec_ok(pg_conn, simple_sql)
    h.check(obs_s["status"] == PGRES_TUPLES_OK, f"{context_prefix}.simple status: {obs_s}")
    h.check(obs_s["rows_text"] == [[exp_text]], f"{context_prefix}.simple rows: {obs_s}")
    _assert_not_float53_rounded(h, val, obs_s["rows_text"][0][0], None, f"{context_prefix}.simple")
    f_simple = abs_assert_pg_field(
        h, obs_s["fields"][0], tname, expected_format=0, context=f"{context_prefix}.simple"
    )

    # 2. PQexecParams text & binary
    param_sql = _pg_param_sql(style, spec)
    obs_et = h.pg_exec_params(
        pg_conn,
        param_sql,
        param_types=[oid],
        param_values=[abs_pg_encode_param(tname, val, 0)],
        param_formats=[0],
        result_format=0,
    )
    h.check(
        obs_et["status"] == PGRES_TUPLES_OK and obs_et["rows_text"] == [[exp_text]],
        f"{context_prefix}.exec_params_text: {obs_et}",
    )
    _assert_not_float53_rounded(h, val, obs_et["rows_text"][0][0], None, f"{context_prefix}.exec_params_text")
    f_et = abs_assert_pg_field(
        h, obs_et["fields"][0], tname, expected_format=0, context=f"{context_prefix}.exec_params_text"
    )

    obs_eb = h.pg_exec_params(
        pg_conn,
        param_sql,
        param_types=[oid],
        param_values=[abs_pg_encode_param(tname, val, 1)],
        param_formats=[1],
        result_format=1,
    )
    h.check(
        obs_eb["status"] == PGRES_TUPLES_OK and obs_eb["rows"] == [[exp_bin]],
        f"{context_prefix}.exec_params_bin: {obs_eb}",
    )
    _assert_not_float53_rounded(h, val, exp_text, obs_eb["rows"][0][0], f"{context_prefix}.exec_params_bin")
    f_eb = abs_assert_pg_field(
        h, obs_eb["fields"][0], tname, expected_format=1, context=f"{context_prefix}.exec_params_bin"
    )

    # 3. PQexecPrepared text & binary (rebindable same statement)
    obs_pt = h.pg_exec_prepared(
        pg_conn,
        stmt_name,
        param_values=[abs_pg_encode_param(tname, val, 0)],
        param_formats=[0],
        result_format=0,
    )
    h.check(
        obs_pt["status"] == PGRES_TUPLES_OK and obs_pt["rows_text"] == [[exp_text]],
        f"{context_prefix}.exec_prep_text: {obs_pt}",
    )
    _assert_not_float53_rounded(h, val, obs_pt["rows_text"][0][0], None, f"{context_prefix}.exec_prep_text")
    f_pt = abs_assert_pg_field(
        h, obs_pt["fields"][0], tname, expected_format=0, context=f"{context_prefix}.exec_prep_text"
    )

    obs_pb = h.pg_exec_prepared(
        pg_conn,
        stmt_name,
        param_values=[abs_pg_encode_param(tname, val, 1)],
        param_formats=[1],
        result_format=1,
    )
    h.check(
        obs_pb["status"] == PGRES_TUPLES_OK and obs_pb["rows"] == [[exp_bin]],
        f"{context_prefix}.exec_prep_bin: {obs_pb}",
    )
    _assert_not_float53_rounded(h, val, exp_text, obs_pb["rows"][0][0], f"{context_prefix}.exec_prep_bin")
    f_pb = abs_assert_pg_field(
        h, obs_pb["fields"][0], tname, expected_format=1, context=f"{context_prefix}.exec_prep_bin"
    )

    h.check(h.pg_tx_status(pg_conn) == "I", f"{context_prefix} PG tx_status must remain I")
    return {
        "type": tname,
        "style": style,
        "input": val,
        "expected_text": exp_text,
        "expected_binary_hex": exp_bin,
        "simple_field": f_simple,
        "exec_params_text_field": f_et,
        "exec_params_binary_field": f_eb,
        "exec_prepared_text_field": f_pt,
        "exec_prepared_binary_field": f_pb,
    }


def _eval_mysql_bound_single(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    stmt_id: int,
    val: int,
    context_prefix: str,
    *,
    is_local_tidb: bool = True,
    also_bind_int32: bool = False,
) -> dict[str, Any]:
    """Evaluate a valid MySQL ABS bound via COM_QUERY and COM_STMT_EXECUTE (plus optional LONG bind)."""
    expected_str = str(abs(val))

    ord_sql = f"SELECT ABS(CAST({val} AS SIGNED)) AS v"
    res_o = h.mysql_ok(mysql_conn, ord_sql)
    h.check(res_o["rows"] == [[expected_str]], f"{context_prefix}.com_query rows: {res_o}")
    _assert_not_float53_rounded(h, val, res_o["rows"][0][0], None, f"{context_prefix}.com_query")
    warn_o = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_ord = abs_assert_mysql_column(
        h,
        res_o["columns"][0],
        warnings=res_o["warnings"],
        show_warnings_rows=warn_o,
        context=f"{context_prefix}.com_query",
    )

    res_p = mysql_conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONGLONG, val)])
    h.check(
        res_p["ok"] and res_p["rows"] == [[expected_str]],
        f"{context_prefix}.com_stmt_execute(LONGLONG) rows: {res_p}",
    )
    _assert_not_float53_rounded(h, val, res_p["rows"][0][0], None, f"{context_prefix}.com_stmt_execute")
    warn_p = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_prep = abs_assert_mysql_column(
        h,
        res_p["columns"][0],
        warnings=res_p["warnings"],
        show_warnings_rows=warn_p,
        allow_tidb_plan_cache_skip_warning=is_local_tidb,
        context=f"{context_prefix}.com_stmt_execute",
    )

    res_i32_col: dict[str, Any] | None = None
    if also_bind_int32:
        res_i32 = mysql_conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, val)])
        h.check(
            res_i32["ok"] and res_i32["rows"] == [[expected_str]],
            f"{context_prefix}.com_stmt_execute(LONG) rows: {res_i32}",
        )
        warn_i32 = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        res_i32_col = abs_assert_mysql_column(
            h,
            res_i32["columns"][0],
            warnings=res_i32["warnings"],
            show_warnings_rows=warn_i32,
            allow_tidb_plan_cache_skip_warning=is_local_tidb,
            context=f"{context_prefix}.com_stmt_execute_i32",
        )

    return {
        "input": val,
        "expected": expected_str,
        "ordinary_sql": ord_sql,
        "ordinary_column": c_ord,
        "ordinary_warnings": res_o["warnings"],
        "ordinary_show_warnings": warn_o,
        "ordinary_status_flags": res_o["status_flags"],
        "prepared_column": c_prep,
        "prepared_warnings": res_p["warnings"],
        "prepared_show_warnings": warn_p,
        "prepared_status_flags": res_p["status_flags"],
        "prepared_int32_bind_column": res_i32_col,
    }


def _eval_pg_null_and_zero_desc(
    h: CoexistHarness, pg_conn: Any, context_prefix: str
) -> dict[str, Any]:
    """Verify PG NULL and zero-row (WHERE 1=0) boundary descriptions remain intact."""
    out: dict[str, Any] = {}
    for spec, sample_val in ((ABS_PG_INT4_SPEC, -INT4_MAX), (ABS_PG_INT8_SPEC, -FLOAT53_PREC)):
        tname = spec["type_name"]
        oid = spec["oid"]
        obs_null = h.pg_exec_ok(pg_conn, _pg_literal_sql("pg_catalog_cast", spec, None))
        h.check(obs_null["rows_text"] == [[None]] and obs_null["rows"] == [[None]], f"{context_prefix}.{tname}.null: {obs_null}")
        f_null = abs_assert_pg_field(h, obs_null["fields"][0], tname, expected_format=0, context=f"{context_prefix}.{tname}.null")

        obs_z = h.pg_exec_params(
            pg_conn,
            _pg_param_sql("pg_catalog_cast", spec, zero_row=True),
            param_types=[oid],
            param_values=[abs_pg_encode_param(tname, sample_val, 1)],
            param_formats=[1],
            result_format=1,
        )
        h.check(obs_z["status"] == PGRES_TUPLES_OK and obs_z["rows"] == [], f"{context_prefix}.{tname}.zero: {obs_z}")
        f_zero = abs_assert_pg_field(h, obs_z["fields"][0], tname, expected_format=1, context=f"{context_prefix}.{tname}.zero")
        out[tname] = {"null_field": f_null, "zero_row_binary_field": f_zero}
    return out


def _eval_mysql_null_and_zero_desc(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    stmt_id: int,
    context_prefix: str,
    *,
    is_local_tidb: bool = True,
) -> dict[str, Any]:
    """Verify MySQL NULL and zero-row (WHERE 1=0) signed ABS descriptions remain intact."""
    ord_n = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(NULL AS SIGNED)) AS v")
    h.check(ord_n["rows"] == [[None]], f"{context_prefix}.ord_null: {ord_n}")
    w_on = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_on = abs_assert_mysql_column(
        h, ord_n["columns"][0], warnings=ord_n["warnings"], show_warnings_rows=w_on, context=f"{context_prefix}.ord_null"
    )

    prep_n = mysql_conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONGLONG, None)])
    h.check(prep_n["ok"] and prep_n["rows"] == [[None]], f"{context_prefix}.prep_null: {prep_n}")
    w_pn = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_pn = abs_assert_mysql_column(
        h,
        prep_n["columns"][0],
        warnings=prep_n["warnings"],
        show_warnings_rows=w_pn,
        allow_tidb_plan_cache_skip_warning=is_local_tidb,
        context=f"{context_prefix}.prep_null",
    )

    ord_z = h.mysql_ok(mysql_conn, f"SELECT ABS(CAST({-FLOAT53_PREC} AS SIGNED)) AS v WHERE 1=0")
    h.check(ord_z["rows"] == [], f"{context_prefix}.ord_zero: {ord_z}")
    w_oz = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_oz = abs_assert_mysql_column(
        h, ord_z["columns"][0], warnings=ord_z["warnings"], show_warnings_rows=w_oz, context=f"{context_prefix}.ord_zero"
    )

    return {
        "ordinary_null_column": c_on,
        "ordinary_null_warnings": ord_n["warnings"],
        "prepared_null_column": c_pn,
        "prepared_null_warnings": prep_n["warnings"],
        "prepared_null_show_warnings": w_pn,
        "ordinary_zero_column": c_oz,
        "ordinary_zero_warnings": ord_z["warnings"],
    }


def _eval_pg_overflow_stages_single_endpoint(
    h: CoexistHarness,
    pg_conn: Any,
    spec: dict[str, Any],
    min_val: int,
    stmt_names_by_style: dict[str, str],
    context_prefix: str,
) -> dict[str, Any]:
    """Evaluate PG overflow on constant CAST (Simple & Extended) and bound params (text/bin), recording stages."""
    tname = spec["type_name"]
    oid = spec["oid"]
    results_by_style: dict[str, Any] = {}
    for style in PG_STYLES:
        c_sql = _pg_literal_sql(style, spec, min_val)
        p_sql = _pg_param_sql(style, spec)
        sname = stmt_names_by_style[f"{tname}:{style}"]

        # 1. Explicit CAST constant via Simple protocol
        s_err_obs = h.pg_exec(pg_conn, c_sql)
        s_err = abs_assert_pg_error_no_result(
            h,
            s_err_obs,
            "22003",
            actual_tx_status=h.pg_tx_status(pg_conn),
            expected_tx_status="I",
            context=f"{context_prefix}.{tname}.{style}.simple_const",
        )

        # 2. Explicit CAST constant via Extended PQprepare / PQexecPrepared (record exact failure stage)
        cname = f"ovf_c_{tname}_{style}"
        p_const = h.pg_prepare(pg_conn, cname, c_sql, [])
        if p_const["status"] == PGRES_FATAL_ERROR:
            c_ext_stage = "prepare_const_fold"
            c_ext_err = abs_assert_pg_error_no_result(
                h,
                p_const,
                "22003",
                actual_tx_status=h.pg_tx_status(pg_conn),
                expected_tx_status="I",
                context=f"{context_prefix}.{tname}.{style}.prepare_const",
            )
        else:
            h.check(p_const["status"] == PGRES_COMMAND_OK, f"{context_prefix} prepare const: {p_const}")
            try:
                ex_const = h.pg_exec_prepared(pg_conn, cname, [])
                c_ext_stage = "execute_const_fold"
                c_ext_err = abs_assert_pg_error_no_result(
                    h,
                    ex_const,
                    "22003",
                    actual_tx_status=h.pg_tx_status(pg_conn),
                    expected_tx_status="I",
                    context=f"{context_prefix}.{tname}.{style}.exec_const",
                )
            finally:
                h.pg_exec(pg_conn, f"DEALLOCATE {cname}")

        # 3. Bound parameter via PQexecParams (text & binary)
        et_obs = h.pg_exec_params(
            pg_conn,
            p_sql,
            param_types=[oid],
            param_values=[abs_pg_encode_param(tname, min_val, 0)],
            param_formats=[0],
            result_format=0,
        )
        et_err = abs_assert_pg_error_no_result(
            h,
            et_obs,
            "22003",
            actual_tx_status=h.pg_tx_status(pg_conn),
            expected_tx_status="I",
            context=f"{context_prefix}.{tname}.{style}.exec_params_text",
        )

        eb_obs = h.pg_exec_params(
            pg_conn,
            p_sql,
            param_types=[oid],
            param_values=[abs_pg_encode_param(tname, min_val, 1)],
            param_formats=[1],
            result_format=1,
        )
        eb_err = abs_assert_pg_error_no_result(
            h,
            eb_obs,
            "22003",
            actual_tx_status=h.pg_tx_status(pg_conn),
            expected_tx_status="I",
            context=f"{context_prefix}.{tname}.{style}.exec_params_bin",
        )

        # 4. Prepared statement rebind cycle: overflow -> valid recovery -> overflow -> valid recovery
        pt_obs = h.pg_exec_prepared(
            pg_conn,
            sname,
            param_values=[abs_pg_encode_param(tname, min_val, 0)],
            param_formats=[0],
            result_format=0,
        )
        pt_err = abs_assert_pg_error_no_result(
            h,
            pt_obs,
            "22003",
            actual_tx_status=h.pg_tx_status(pg_conn),
            expected_tx_status="I",
            context=f"{context_prefix}.{tname}.{style}.prep_text_ovf",
        )

        # Immediate valid rebind on same prepared statement
        rec_val = -INT4_MAX if tname == "int4" else -FLOAT53_PREC
        rec_t = h.pg_exec_prepared(
            pg_conn,
            sname,
            param_values=[abs_pg_encode_param(tname, rec_val, 0)],
            param_formats=[0],
            result_format=0,
        )
        h.check(
            rec_t["status"] == PGRES_TUPLES_OK and rec_t["rows_text"] == [[str(abs(rec_val))]],
            f"{context_prefix}.{tname}.{style}.prep_text_rebind_rec: {rec_t}",
        )
        f_rec_t = abs_assert_pg_field(
            h, rec_t["fields"][0], tname, expected_format=0, context=f"{context_prefix}.{tname}.{style}.prep_text_rebind_rec"
        )

        pb_obs = h.pg_exec_prepared(
            pg_conn,
            sname,
            param_values=[abs_pg_encode_param(tname, min_val, 1)],
            param_formats=[1],
            result_format=1,
        )
        pb_err = abs_assert_pg_error_no_result(
            h,
            pb_obs,
            "22003",
            actual_tx_status=h.pg_tx_status(pg_conn),
            expected_tx_status="I",
            context=f"{context_prefix}.{tname}.{style}.prep_bin_ovf",
        )

        rec_b = h.pg_exec_prepared(
            pg_conn,
            sname,
            param_values=[abs_pg_encode_param(tname, rec_val, 1)],
            param_formats=[1],
            result_format=1,
        )
        exp_rec_b = abs_pg_expected_cell(tname, rec_val, 1)
        h.check(
            rec_b["status"] == PGRES_TUPLES_OK and rec_b["rows"] == [[exp_rec_b]],
            f"{context_prefix}.{tname}.{style}.prep_bin_rebind_rec: {rec_b}",
        )
        f_rec_b = abs_assert_pg_field(
            h, rec_b["fields"][0], tname, expected_format=1, context=f"{context_prefix}.{tname}.{style}.prep_bin_rebind_rec"
        )

        results_by_style[style] = {
            "simple_const_stage": "simple_execute",
            "simple_const_error": s_err,
            "extended_const_stage": c_ext_stage,
            "extended_const_error": c_ext_err,
            "exec_params_text_stage": "execute_param_text",
            "exec_params_text_error": et_err,
            "exec_params_bin_stage": "execute_param_binary",
            "exec_params_bin_error": eb_err,
            "prepared_text_stage": "execute_prepared_text",
            "prepared_text_error": pt_err,
            "prepared_bin_stage": "execute_prepared_binary",
            "prepared_bin_error": pb_err,
            "rebind_recovery_input": rec_val,
            "rebind_recovery_text_field": f_rec_t,
            "rebind_recovery_bin_field": f_rec_b,
        }
    return results_by_style


def _assert_mysql_overflow_error(
    h: CoexistHarness,
    res: dict[str, Any],
    *,
    context: str,
) -> dict[str, Any]:
    """Assert MySQL INT8_MIN overflow (1690/22003) with zero rows, recording pre- vs mid-resultset framing.

    TiDB/AsterSQL may reject constant/bound overflow before ColumnDefinition41 (`column_count == 0`),
    whereas MySQL 8.0 evaluates `ABS(CAST(... AS SIGNED))` during row streaming after sending
    ColumnDefinition41 (`column_count == 1`, `rows == []`). Both MUST emit zero rows and 1690/22003.
    """
    h.check(not res["ok"], f"[{context}] expected MySQL overflow error: {res}")
    h.check(res["error_code"] == 1690, f"[{context}] expected MySQL error_code=1690: {res}")
    h.check(res["sqlstate"] == "22003", f"[{context}] expected MySQL sqlstate=22003: {res}")
    h.check(bool(res["message"]), f"[{context}] expected non-empty MySQL error message: {res}")
    h.check(res["rows"] == [], f"[{context}] MySQL overflow error must emit zero rows: {res}")
    cols = res.get("columns", [])
    h.check(len(cols) in (0, 1), f"[{context}] unexpected column count on overflow error: {res}")
    col_meta: dict[str, Any] | None = None
    if len(cols) == 1:
        col_meta = abs_assert_mysql_column(h, cols[0], context=f"{context}.err_col_desc")
        framing = "after_column_def_zero_rows"
    else:
        framing = "before_column_def_zero_rows"
    return {
        "error_code": res["error_code"],
        "sqlstate": res["sqlstate"],
        "message": res["message"],
        "column_count": len(cols),
        "column_def": col_meta,
        "row_count": len(res["rows"]),
        "error_framing": framing,
        "status_flags": res.get("status_flags", 0),
        "warnings": res.get("warnings", 0),
    }


def _eval_mysql_int8_min_overflow(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    stmt_id: int,
    context_prefix: str,
    *,
    is_local_tidb: bool = True,
) -> dict[str, Any]:
    """Evaluate MySQL INT8_MIN (-9223372036854775808) overflow (1690/22003) on COM_QUERY & COM_STMT_EXECUTE + recovery."""
    const_sql = f"SELECT ABS(CAST({INT8_MIN} AS SIGNED)) AS v"
    c_res = mysql_conn.query(const_sql)
    c_err = _assert_mysql_overflow_error(
        h, c_res, context=f"{context_prefix}.com_query_int8_min"
    )

    p_res = mysql_conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONGLONG, INT8_MIN)])
    p_err = _assert_mysql_overflow_error(
        h, p_res, context=f"{context_prefix}.com_stmt_int8_min"
    )

    # Immediate recovery on both COM_QUERY and COM_STMT_EXECUTE (including -2147483648 & -FLOAT53_PREC)
    rec_o = h.mysql_ok(mysql_conn, f"SELECT ABS(CAST({INT4_MIN} AS SIGNED)) AS v")
    h.check(rec_o["rows"] == [["2147483648"]], f"{context_prefix}.rec_ord: {rec_o}")
    w_ro = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_ro = abs_assert_mysql_column(
        h, rec_o["columns"][0], warnings=rec_o["warnings"], show_warnings_rows=w_ro, context=f"{context_prefix}.rec_ord"
    )

    rec_p = mysql_conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONGLONG, -FLOAT53_PREC)])
    h.check(rec_p["ok"] and rec_p["rows"] == [[str(FLOAT53_PREC)]], f"{context_prefix}.rec_prep: {rec_p}")
    w_rp = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_rp = abs_assert_mysql_column(
        h,
        rec_p["columns"][0],
        warnings=rec_p["warnings"],
        show_warnings_rows=w_rp,
        allow_tidb_plan_cache_skip_warning=is_local_tidb,
        context=f"{context_prefix}.rec_prep",
    )

    return {
        "com_query_stage": "com_query",
        "com_query_error": c_err,
        "com_stmt_stage": "com_stmt_execute",
        "com_stmt_error": p_err,
        "recovery_ord_rows": rec_o["rows"],
        "recovery_ord_column": c_ro,
        "recovery_prep_rows": rec_p["rows"],
        "recovery_prep_column": c_rp,
        "recovery_prep_warnings": rec_p["warnings"],
        "recovery_prep_show_warnings": w_rp,
    }


def _read_mysql_raw_result_packets(
    client: MysqlWireClient, cmd_payload: bytes
) -> tuple[list[dict[str, Any]], list[bytes]]:
    client._write_packet(0, cmd_payload)
    _, head = client._read_packet()
    assert head and head[0] not in (0xFF, 0x00), f"expected resultset header, got {head[:16]!r}"
    col_count = head[0]
    assert col_count == 1, f"expected 1 column, got {col_count}"
    cols: list[dict[str, Any]] = []
    for _ in range(col_count):
        _, cpkt = client._read_packet()
        cols.append(client._parse_column_def(cpkt))
    _, eof1 = client._read_packet()
    assert client._is_eof(eof1), f"expected EOF after columns: {eof1!r}"
    raw_rows: list[bytes] = []
    while True:
        _, rpkt = client._read_packet()
        if client._is_eof(rpkt):
            break
        assert rpkt[0] != 0xFF, f"unexpected ERR packet during row stream: {rpkt!r}"
        raw_rows.append(rpkt)
    return cols, raw_rows


def _build_mysql_stmt_exec_payload(stmt_id: int, param_type: int, val: int) -> bytes:
    payload = bytearray()
    payload.append(0x17)  # COM_STMT_EXECUTE
    payload.extend(struct.pack("<IBI", int(stmt_id), 0, 1))
    payload.append(0x00)  # non-NULL
    payload.append(0x01)  # new_params_bound_flag
    payload.extend(struct.pack("<BB", int(param_type), 0))
    if param_type == MYSQL_TYPE_LONG:
        payload.extend(struct.pack("<i", int(val)))
    elif param_type == MYSQL_TYPE_LONGLONG:
        payload.extend(struct.pack("<q", int(val)))
    else:
        raise ValueError(f"unsupported param_type: {param_type}")
    return bytes(payload)


def _probe_mysql_wire_bounds_binary(
    h: CoexistHarness,
    client: MysqlWireClient,
    context_prefix: str,
) -> dict[str, Any]:
    """Verify exact MySQL binary row payloads (0x00 0x00 + little-endian int64) for all valid bounds."""
    prep = client.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v")
    h.check(prep["ok"] and prep["num_columns"] == 1, f"{context_prefix} wire prep: {prep}")
    stmt_id = prep["stmt_id"]
    raw_hex_by_val: dict[str, str] = {}
    cols_by_val: dict[str, dict[str, Any]] = {}
    try:
        for val in MYSQL_WIRE_BINARY_SAMPLES:
            cols, raw_rows = _read_mysql_raw_result_packets(
                client, _build_mysql_stmt_exec_payload(stmt_id, MYSQL_TYPE_LONGLONG, val)
            )
            exp_pkt = b"\x00\x00" + struct.pack("<q", abs(val))
            h.check(
                len(raw_rows) == 1 and raw_rows[0] == exp_pkt,
                f"{context_prefix} binary row mismatch for val={val}: got={raw_rows!r} exp={exp_pkt.hex()}",
            )
            if abs(val) == FLOAT53_PREC:
                bad_pkt = b"\x00\x00" + struct.pack("<q", FLOAT53_ROUNDED)
                h.check(raw_rows[0] != bad_pkt, f"{context_prefix} MySQL binary rounded 2^53+1!")
            c_norm = abs_assert_mysql_column(h, cols[0], context=f"{context_prefix}.bin_{val}")
            raw_hex_by_val[str(val)] = raw_rows[0].hex()
            cols_by_val[str(val)] = c_norm

        # Also verify MYSQL_TYPE_LONG binding of -2147483648 produces exact int64 +2147483648
        cols_i32, raw_rows_i32 = _read_mysql_raw_result_packets(
            client, _build_mysql_stmt_exec_payload(stmt_id, MYSQL_TYPE_LONG, INT4_MIN)
        )
        exp_i32_pkt = b"\x00\x00" + struct.pack("<q", 2147483648)
        h.check(
            len(raw_rows_i32) == 1 and raw_rows_i32[0] == exp_i32_pkt,
            f"{context_prefix} MYSQL_TYPE_LONG -2147483648 binary row mismatch: {raw_rows_i32!r}",
        )
        abs_assert_mysql_column(h, cols_i32[0], context=f"{context_prefix}.bin_long_int4_min")
        raw_hex_by_val["int32_bind_-2147483648"] = raw_rows_i32[0].hex()
        return {"binary_row_hex": raw_hex_by_val, "columns": cols_by_val}
    finally:
        client.stmt_close(stmt_id)


def _run_raw_pg_wire_bounds_and_stage(
    h: CoexistHarness,
    version: int,
    label: str,
    pg_ref: dict[str, Any] | None,
) -> dict[str, Any]:
    """Verify RawPgWire exact binary payloads for bounds & BindComplete -> Execute 22003 overflow stages."""
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    stages: list[dict[str, Any]] = []
    valid_payloads: list[dict[str, Any]] = []
    try:
        # 1. Exact binary DataRow payloads for key valid bounds (int4 max, int8 2^53+1, int8 -2147483648)
        for spec, sample_vals in (
            (ABS_PG_INT4_SPEC, (INT4_MAX, -INT4_MAX)),
            (ABS_PG_INT8_SPEC, (FLOAT53_PREC, -FLOAT53_PREC, INT4_MIN, -INT8_MAX)),
        ):
            tname = spec["type_name"]
            oid = spec["oid"]
            pack_fmt = spec["pack_fmt"]
            sql = _pg_param_sql("pg_catalog_cast", spec)
            wire.send_msg(b"P", build_parse("w_ok", sql, [oid]))
            wire.send_msg(b"D", build_describe("S", "w_ok"))
            wire.send_msg(b"S", b"")
            dm = wire.read_until_ready()
            h.check(not any(t == b"E" for t, _ in dm), f"{label} {tname} desc err: {dm}")
            pdesc = parse_param_desc(next(b for t, b in dm if t == b"t"))
            h.check(pdesc == [oid], f"{label} {tname} pdesc: {pdesc}")
            stmt_f = abs_assert_pg_field(
                h, parse_row_desc(next(b for t, b in dm if t == b"T"))[0], tname, expected_format=0, context=f"{label}.{tname}.stmt_desc"
            )
            if pg_ref is not None:
                abs_compare_pg_field_with_ref(
                    h, stmt_f, pg_ref["describe"][f"{tname}:pg_catalog_cast"], label=f"{label}.{tname}.stmt_desc"
                )
            for val in sample_vals:
                raw_in = struct.pack(pack_fmt, val)
                exp_out = struct.pack(pack_fmt, abs(val))
                wire.send_msg(b"B", build_bind("", "w_ok", [1], [raw_in], [1]))
                wire.send_msg(b"D", build_describe("P", ""))
                wire.send_msg(b"E", build_execute("", 0))
                wire.send_msg(b"S", b"")
                msgs = wire.read_until_ready()
                h.check(not any(t == b"E" for t, _ in msgs), f"{label} {tname} val={val} err: {msgs}")
                abs_assert_pg_field(
                    h, parse_row_desc(next(b for t, b in msgs if t == b"T"))[0], tname, expected_format=1, context=f"{label}.{tname}.portal_{val}"
                )
                rows = [parse_data_row(b) for t, b in msgs if t == b"D"]
                h.check(rows == [[exp_out]], f"{label} {tname} val={val} raw binary mismatch: {rows}")
                valid_payloads.append({"type": tname, "input": val, "wire_bin_hex": exp_out.hex()})
            wire.send_msg(b"C", build_close("S", "w_ok"))
            wire.send_msg(b"S", b"")
            wire.read_until_ready()

        # 2. Overflow stage isolation: Parse+Describe OK, Bind+Flush -> BindComplete (text & binary), Execute+Sync -> [E(22003), Z('I')]
        for spec, min_val in ((ABS_PG_INT4_SPEC, INT4_MIN), (ABS_PG_INT8_SPEC, INT8_MIN)):
            tname = spec["type_name"]
            oid = spec["oid"]
            pack_fmt = spec["pack_fmt"]
            for style in PG_STYLES:
                sql = _pg_param_sql(style, spec)
                wire.send_msg(b"P", build_parse("w_ovf", sql, [oid]))
                wire.send_msg(b"D", build_describe("S", "w_ovf"))
                wire.send_msg(b"S", b"")
                dm = wire.read_until_ready()
                h.check(not any(t == b"E" for t, _ in dm), f"{label} {tname}:{style} desc err: {dm}")
                h.check(parse_param_desc(next(b for t, b in dm if t == b"t")) == [oid], f"{label} pdesc")
                abs_assert_pg_field(
                    h, parse_row_desc(next(b for t, b in dm if t == b"T"))[0], tname, expected_format=0, context=f"{label}.{tname}.{style}.ovf_desc"
                )
                for fmt, fmt_lbl in ((0, "text"), (1, "binary")):
                    raw_param = abs_pg_encode_param(tname, min_val, fmt)
                    wire.send_msg(b"B", build_bind("", "w_ovf", [fmt], [raw_param], [fmt]))
                    wire.send_msg(b"H", b"")
                    bind_reply = wire.read_msg()
                    h.check(bind_reply == (b"2", b""), f"{label} {tname}:{style} {fmt_lbl} expected BindComplete: {bind_reply}")

                    wire.send_msg(b"E", build_execute("", 0))
                    wire.send_msg(b"S", b"")
                    exec_msgs = wire.read_until_ready()
                    h.check(
                        [t for t, _ in exec_msgs] == [b"E", b"Z"],
                        f"{label} {tname}:{style} {fmt_lbl} expected [E, Z] with no T/D: {exec_msgs}",
                    )
                    ef = parse_error_fields(exec_msgs[0][1])
                    h.check(ef.get("C") == "22003" and exec_msgs[1] == (b"Z", b"I"), f"{label} err: {ef}")

                    # Immediate recovery on same wire connection
                    wire.send_msg(b"Q", f"SELECT abs((-5)::{tname}) AS v\x00".encode("ascii"))
                    rec_msgs = wire.read_until_ready()
                    h.check(not any(t == b"E" for t, _ in rec_msgs), f"{label} wire recovery err: {rec_msgs}")
                    h.check([parse_data_row(b) for t, b in rec_msgs if t == b"D"] == [[b"5"]], f"{label} wire recovery row")

                    stages.append(
                        {
                            "type": tname,
                            "style": style,
                            "format": fmt_lbl,
                            "min_val": min_val,
                            "bind_stage": "BindComplete",
                            "execute_stage_sqlstate": ef.get("C", ""),
                            "ready_status": "I",
                            "recovery_row": "5",
                        }
                    )
                wire.send_msg(b"C", build_close("S", "w_ovf"))
                wire.send_msg(b"S", b"")
                cm = wire.read_until_ready()
                h.check(not any(t == b"E" for t, _ in cm), f"{label} {tname}:{style} close err: {cm}")
        return {"wire_version": label, "valid_binary_payloads": valid_payloads, "overflow_stages": stages}
    finally:
        h.close_pg_wire(wire)


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay the full PG bounds, -2147483648 int4 vs int8 domain diff, int8_min, NULL/zero, and tx recovery on PG ref."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    ref_data: dict[str, Any] = {
        "describe": {},
        "valid_bounds": {},
        "int4_min_overflow": {},
        "int8_min_overflow": {},
        "null_zero": {},
        "tx_recovery": {},
    }
    stmt_names: dict[str, str] = {}
    try:
        for spec in PG_SPECS:
            tname = spec["type_name"]
            oid = spec["oid"]
            bounds = INT4_VALID_BOUNDS if tname == "int4" else INT8_VALID_BOUNDS
            for style in PG_STYLES:
                key = f"{tname}:{style}"
                sname = f"ref_bnd_{tname}_{style}"
                p = h.pg_prepare(pg_ref, sname, _pg_param_sql(style, spec), [oid])
                h.check(p["status"] == PGRES_COMMAND_OK, f"PG ref prepare {key}: {p}")
                stmt_names[key] = sname
                d = h.pg_describe_prepared(pg_ref, sname)
                h.check(d["status"] == PGRES_COMMAND_OK and len(d["fields"]) == 1, f"PG ref desc {key}: {d}")
                ref_data["describe"][key] = abs_assert_pg_field(
                    h, d["fields"][0], tname, expected_format=0, context=f"pg_ref.desc.{key}"
                )
                ref_data["valid_bounds"][key] = {}
                for val in bounds:
                    ref_data["valid_bounds"][key][str(val)] = _eval_pg_bound_single(
                        h, pg_ref, spec, style, val, sname, f"pg_ref.{key}.{val}"
                    )

        ref_data["int4_min_overflow"] = _eval_pg_overflow_stages_single_endpoint(
            h, pg_ref, ABS_PG_INT4_SPEC, INT4_MIN, stmt_names, "pg_ref.int4_min"
        )
        ref_data["int8_min_overflow"] = _eval_pg_overflow_stages_single_endpoint(
            h, pg_ref, ABS_PG_INT8_SPEC, INT8_MIN, stmt_names, "pg_ref.int8_min"
        )
        ref_data["null_zero"] = _eval_pg_null_and_zero_desc(h, pg_ref, "pg_ref.nz")

        # Explicit tx abort/recovery calibration on PG reference
        h.pg_exec_ok(pg_ref, "BEGIN")
        h.check(h.pg_tx_status(pg_ref) == "T", "PG ref tx must be T")
        tx_ovf = abs_assert_pg_error_no_result(
            h,
            h.pg_exec(pg_ref, f"SELECT pg_catalog.abs(CAST(({INT4_MIN}) AS integer)) AS v"),
            "22003",
            actual_tx_status=h.pg_tx_status(pg_ref),
            expected_tx_status="E",
            context="pg_ref.tx_int4_min",
        )
        tx_aborted = abs_assert_pg_error_no_result(
            h,
            h.pg_exec(pg_ref, "SELECT abs((-1)::int4) AS v"),
            "25P02",
            actual_tx_status=h.pg_tx_status(pg_ref),
            expected_tx_status="E",
            context="pg_ref.tx_25P02",
        )
        h.pg_exec_ok(pg_ref, "ROLLBACK")
        h.check(h.pg_tx_status(pg_ref) == "I", "PG ref tx after ROLLBACK")
        tx_rec = h.pg_exec_ok(pg_ref, "SELECT abs((-19)::int4) AS v")
        h.check(tx_rec["rows_text"] == [["19"]], f"PG ref tx recovery: {tx_rec}")
        ref_data["tx_recovery"] = {
            "overflow": tx_ovf,
            "aborted": tx_aborted,
            "recovered_rows": tx_rec["rows_text"],
            "recovered_field": abs_assert_pg_field(h, tx_rec["fields"][0], "int4", expected_format=0, context="pg_ref.tx_rec"),
        }

        exact_pg = h.mark_pg_reference_replayed("abs_bounds_pg_reference_replay")
        h.record_stage(
            "abs_bounds_reference",
            "pg_reference_replay",
            "pg",
            {
                "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
                "exact_target_180006": exact_pg,
                "describe": ref_data["describe"],
                "int4_min_const_ext_stage": {
                    k: v["extended_const_stage"] for k, v in ref_data["int4_min_overflow"].items()
                },
                "int8_min_const_ext_stage": {
                    k: v["extended_const_stage"] for k, v in ref_data["int8_min_overflow"].items()
                },
                "tx_recovery": ref_data["tx_recovery"],
            },
            capability=CAPABILITY,
        )
        return ref_data, exact_pg
    finally:
        if h.pg_tx_status(pg_ref) in ("T", "E"):
            h.pg_exec(pg_ref, "ROLLBACK")
        for sname in stmt_names.values():
            try:
                h.pg_exec(pg_ref, f"DEALLOCATE {sname}")
            except Exception as err:
                h.cleanup_errors.append(f"pg_ref deallocate {sname}: {err}")
        h.close_pg(pg_ref)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay the full MySQL bounds, -2147483648 valid, INT8_MIN overflow, wire binary, and NULL/zero matrix on MySQL ref."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None

    ref_id: int | None = None
    try:
        prep = my_ref.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v")
        h.check(prep["ok"] and prep["num_params"] == 1 and prep["num_columns"] == 1, f"MySQL ref prep: {prep}")
        ref_id = prep["stmt_id"]
        prep_col = abs_assert_mysql_column(h, prep["column_defs"][0], context="mysql_ref.prep_desc")

        valid_map: dict[str, Any] = {}
        for val in MYSQL_VALID_BOUNDS:
            valid_map[str(val)] = _eval_mysql_bound_single(
                h,
                my_ref,
                ref_id,
                val,
                f"mysql_ref.{val}",
                is_local_tidb=False,
                also_bind_int32=(val == INT4_MIN),
            )

        int8_ovf = _eval_mysql_int8_min_overflow(h, my_ref, ref_id, "mysql_ref.int8_min", is_local_tidb=False)
        nz = _eval_mysql_null_and_zero_desc(h, my_ref, ref_id, "mysql_ref.nz", is_local_tidb=False)
        wire_bin = _probe_mysql_wire_bounds_binary(h, my_ref, "mysql_ref.wire")

        h.mark_mysql_reference_replayed("abs_bounds_mysql_reference_replay")
        ref_data = {
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "prepare_column": prep_col,
            "valid_bounds": valid_map,
            "int8_min_overflow": int8_ovf,
            "null_zero": nz,
            "wire_binary": wire_bin,
        }
        h.record_stage(
            "abs_bounds_reference",
            "mysql_reference_replay",
            "mysql",
            {
                "version": ref_data["version"],
                "prepare_column": prep_col,
                "int4_min_expected": valid_map[str(INT4_MIN)]["expected"],
                "int8_min_overflow": int8_ovf,
                "wire_binary_hex": wire_bin["binary_row_hex"],
            },
            capability=CAPABILITY,
        )
        return ref_data
    finally:
        if ref_id is not None:
            try:
                my_ref.stmt_close(ref_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref stmt_close: {err}")
        h.close_mysql(my_ref)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_15_abs_bounds", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        mysql_m = h.open_mysql(database=db_d)
        pg_init = h.open_pg(dbname=db_d)
        h.configure_rc_isolation(pg_init, mysql_m)

        before_snap = _capture_snapshot_and_mapping(h, pg_init, mysql_m)
        h.record_case(
            "abs_bounds_identity_and_initial_snapshot",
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

        # Replay real reference instances (if configured) before local business cases
        pg_ref, pg_ref_exact = _replay_pg_reference(h)
        my_ref = _replay_mysql_reference(h)
        both_refs_replayed = pg_ref is not None and my_ref is not None
        both_refs_exact = pg_ref_exact and my_ref is not None

        prep_m = mysql_m.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v")
        h.check(
            prep_m["ok"] and prep_m["num_params"] == 1 and prep_m["num_columns"] == 1,
            f"local MySQL prepare failed: {prep_m}",
        )
        my_stmt_id = prep_m["stmt_id"]
        my_prep_col = abs_assert_mysql_column(h, prep_m["column_defs"][0], context="local.mysql.prep_desc")
        my_prep_diff = abs_compare_mysql_column_with_ref(
            h,
            my_prep_col,
            my_ref["prepare_column"] if my_ref is not None else None,
            label="local.mysql.prep_desc",
        )
        h.record_stage(
            "abs_bounds_mysql_prepare",
            "prepare_describe",
            "mysql",
            {"column_def": my_prep_col, "ref_diff": my_prep_diff},
            capability=CAPABILITY,
        )

        business_case_ids: list[str] = []
        try:
            for mode_label, extra_params in h.protocol_modes():
                pg_conn = h.open_pg(dbname=db_d, extra_params=extra_params)
                stmt_names: dict[str, str] = {}
                describe_summary: dict[str, Any] = {}
                try:
                    for spec in PG_SPECS:
                        tname = spec["type_name"]
                        oid = spec["oid"]
                        for style in PG_STYLES:
                            key = f"{tname}:{style}"
                            sname = f"abs_b_{tname}_{style}"
                            p = h.pg_prepare(pg_conn, sname, _pg_param_sql(style, spec), [oid])
                            h.check(p["status"] == PGRES_COMMAND_OK, f"{mode_label} prepare {key}: {p}")
                            stmt_names[key] = sname
                            d = h.pg_describe_prepared(pg_conn, sname)
                            h.check(
                                d["status"] == PGRES_COMMAND_OK and len(d["fields"]) == 1,
                                f"{mode_label} describe {key}: {d}",
                            )
                            d_field = abs_assert_pg_field(
                                h, d["fields"][0], tname, expected_format=0, context=f"{mode_label}.desc.{key}"
                            )
                            d_diff = abs_compare_pg_field_with_ref(
                                h,
                                d_field,
                                pg_ref["describe"][key] if pg_ref is not None else None,
                                label=f"{mode_label}.desc.{key}",
                            )
                            describe_summary[key] = {"field": d_field, "ref_diff": d_diff}

                    # ---------------------------------------------------------
                    # Business Case 1: Interleaved P -> M -> P exact valid bounds + NULL/zero desc
                    # ---------------------------------------------------------
                    pmp_cid = f"abs_bounds_exact_P_M_P_{mode_label}"
                    pg_i4_res: dict[str, dict[str, Any]] = {s: {} for s in PG_STYLES}
                    pg_i8_res: dict[str, dict[str, Any]] = {s: {} for s in PG_STYLES}
                    my_res: dict[str, Any] = {}

                    # P (int4 ±INT4_MAX) -> M (all 7 valid signed bounds including -2147483648) -> P (int8 ±INT8_MAX, ±(2^53+1), -2147483648)
                    for val in INT4_VALID_BOUNDS:
                        for style in PG_STYLES:
                            pg_i4_res[style][str(val)] = _eval_pg_bound_single(
                                h, pg_conn, ABS_PG_INT4_SPEC, style, val, stmt_names[f"int4:{style}"],
                                f"{pmp_cid}.pg_i4.{style}.{val}",
                            )
                    for val in MYSQL_VALID_BOUNDS:
                        my_res[str(val)] = _eval_mysql_bound_single(
                            h,
                            mysql_m,
                            my_stmt_id,
                            val,
                            f"{pmp_cid}.mysql.{val}",
                            is_local_tidb=True,
                            also_bind_int32=(val == INT4_MIN),
                        )
                    for val in INT8_VALID_BOUNDS:
                        for style in PG_STYLES:
                            pg_i8_res[style][str(val)] = _eval_pg_bound_single(
                                h, pg_conn, ABS_PG_INT8_SPEC, style, val, stmt_names[f"int8:{style}"],
                                f"{pmp_cid}.pg_i8.{style}.{val}",
                            )

                    # Cross-dialect math equivalence on shared valid inputs (including -2147483648 on PG int8 vs MySQL SIGNED)
                    for val in INT4_VALID_BOUNDS:
                        h.check(
                            pg_i4_res["unqualified"][str(val)]["expected_text"]
                            == pg_i4_res["pg_catalog_cast"][str(val)]["expected_text"]
                            == my_res[str(val)]["expected"]
                            == str(abs(val)),
                            f"{pmp_cid} int4/MySQL mismatch at {val}",
                        )
                    for val in INT8_VALID_BOUNDS:
                        h.check(
                            pg_i8_res["unqualified"][str(val)]["expected_text"]
                            == pg_i8_res["pg_catalog_cast"][str(val)]["expected_text"]
                            == my_res[str(val)]["expected"]
                            == str(abs(val)),
                            f"{pmp_cid} int8/MySQL mismatch at {val}",
                        )

                    pg_nz = _eval_pg_null_and_zero_desc(h, pg_conn, f"{pmp_cid}.pg_nz")
                    my_nz = _eval_mysql_null_and_zero_desc(h, mysql_m, my_stmt_id, f"{pmp_cid}.my_nz", is_local_tidb=True)

                    pmp_diffs = {
                        "int4_neg_max": abs_compare_four_endpoints(
                            h,
                            label=f"{pmp_cid}.int4_neg_max",
                            pg_local_field=pg_i4_res["pg_catalog_cast"][str(-INT4_MAX)]["exec_prepared_binary_field"],
                            pg_ref_field=(
                                pg_ref["valid_bounds"]["int4:pg_catalog_cast"][str(-INT4_MAX)]["exec_prepared_binary_field"]
                                if pg_ref is not None else None
                            ),
                            mysql_local_col=my_res[str(-INT4_MAX)]["prepared_column"],
                            mysql_ref_col=(
                                my_ref["valid_bounds"][str(-INT4_MAX)]["prepared_column"]
                                if my_ref is not None else None
                            ),
                            mysql_local_warnings=my_res[str(-INT4_MAX)]["prepared_warnings"],
                            mysql_ref_warnings=(
                                my_ref["valid_bounds"][str(-INT4_MAX)]["prepared_warnings"]
                                if my_ref is not None else 0
                            ),
                            mysql_local_show_warnings=my_res[str(-INT4_MAX)]["prepared_show_warnings"],
                            allow_tidb_plan_cache_skip_warning=True,
                            pg_local_value=pg_i4_res["pg_catalog_cast"][str(-INT4_MAX)]["expected_binary_hex"],
                            pg_ref_value=(
                                pg_ref["valid_bounds"]["int4:pg_catalog_cast"][str(-INT4_MAX)]["expected_binary_hex"]
                                if pg_ref is not None else None
                            ),
                            mysql_local_value=my_res[str(-INT4_MAX)]["expected"],
                            mysql_ref_value=(
                                my_ref["valid_bounds"][str(-INT4_MAX)]["expected"]
                                if my_ref is not None else None
                            ),
                        ),
                        "int8_float53_plus1_neg": abs_compare_four_endpoints(
                            h,
                            label=f"{pmp_cid}.int8_float53_neg",
                            pg_local_field=pg_i8_res["pg_catalog_cast"][str(-FLOAT53_PREC)]["exec_prepared_binary_field"],
                            pg_ref_field=(
                                pg_ref["valid_bounds"]["int8:pg_catalog_cast"][str(-FLOAT53_PREC)]["exec_prepared_binary_field"]
                                if pg_ref is not None else None
                            ),
                            mysql_local_col=my_res[str(-FLOAT53_PREC)]["ordinary_column"],
                            mysql_ref_col=(
                                my_ref["valid_bounds"][str(-FLOAT53_PREC)]["ordinary_column"]
                                if my_ref is not None else None
                            ),
                            mysql_local_warnings=my_res[str(-FLOAT53_PREC)]["ordinary_warnings"],
                            mysql_ref_warnings=(
                                my_ref["valid_bounds"][str(-FLOAT53_PREC)]["ordinary_warnings"]
                                if my_ref is not None else 0
                            ),
                            pg_local_value=pg_i8_res["pg_catalog_cast"][str(-FLOAT53_PREC)]["expected_binary_hex"],
                            pg_ref_value=(
                                pg_ref["valid_bounds"]["int8:pg_catalog_cast"][str(-FLOAT53_PREC)]["expected_binary_hex"]
                                if pg_ref is not None else None
                            ),
                            mysql_local_value=my_res[str(-FLOAT53_PREC)]["expected"],
                            mysql_ref_value=(
                                my_ref["valid_bounds"][str(-FLOAT53_PREC)]["expected"]
                                if my_ref is not None else None
                            ),
                        ),
                        "int8_neg_max": abs_compare_four_endpoints(
                            h,
                            label=f"{pmp_cid}.int8_neg_max",
                            pg_local_field=pg_i8_res["unqualified"][str(-INT8_MAX)]["simple_field"],
                            pg_ref_field=(
                                pg_ref["valid_bounds"]["int8:unqualified"][str(-INT8_MAX)]["simple_field"]
                                if pg_ref is not None else None
                            ),
                            mysql_local_col=my_res[str(-INT8_MAX)]["ordinary_column"],
                            mysql_ref_col=(
                                my_ref["valid_bounds"][str(-INT8_MAX)]["ordinary_column"]
                                if my_ref is not None else None
                            ),
                            pg_local_value=pg_i8_res["unqualified"][str(-INT8_MAX)]["expected_text"],
                            pg_ref_value=(
                                pg_ref["valid_bounds"]["int8:unqualified"][str(-INT8_MAX)]["expected_text"]
                                if pg_ref is not None else None
                            ),
                            mysql_local_value=my_res[str(-INT8_MAX)]["expected"],
                            mysql_ref_value=(
                                my_ref["valid_bounds"][str(-INT8_MAX)]["expected"]
                                if my_ref is not None else None
                            ),
                        ),
                        "int4_min_in_int8_and_mysql_signed": abs_compare_four_endpoints(
                            h,
                            label=f"{pmp_cid}.int4_min_pg_int8_vs_mysql",
                            pg_local_field=pg_i8_res["pg_catalog_cast"][str(INT4_MIN)]["exec_prepared_binary_field"],
                            pg_ref_field=(
                                pg_ref["valid_bounds"]["int8:pg_catalog_cast"][str(INT4_MIN)]["exec_prepared_binary_field"]
                                if pg_ref is not None else None
                            ),
                            mysql_local_col=my_res[str(INT4_MIN)]["prepared_column"],
                            mysql_ref_col=(
                                my_ref["valid_bounds"][str(INT4_MIN)]["prepared_column"]
                                if my_ref is not None else None
                            ),
                            mysql_local_warnings=my_res[str(INT4_MIN)]["prepared_warnings"],
                            mysql_ref_warnings=(
                                my_ref["valid_bounds"][str(INT4_MIN)]["prepared_warnings"]
                                if my_ref is not None else 0
                            ),
                            mysql_local_show_warnings=my_res[str(INT4_MIN)]["prepared_show_warnings"],
                            allow_tidb_plan_cache_skip_warning=True,
                            pg_local_value=pg_i8_res["pg_catalog_cast"][str(INT4_MIN)]["expected_binary_hex"],
                            pg_ref_value=(
                                pg_ref["valid_bounds"]["int8:pg_catalog_cast"][str(INT4_MIN)]["expected_binary_hex"]
                                if pg_ref is not None else None
                            ),
                            mysql_local_value=my_res[str(INT4_MIN)]["expected"],
                            mysql_ref_value=(
                                my_ref["valid_bounds"][str(INT4_MIN)]["expected"]
                                if my_ref is not None else None
                            ),
                        ),
                        "null_and_zero_desc": abs_compare_four_endpoints(
                            h,
                            label=f"{pmp_cid}.null_zero",
                            pg_local_field=pg_nz["int8"]["zero_row_binary_field"],
                            pg_ref_field=(
                                pg_ref["null_zero"]["int8"]["zero_row_binary_field"]
                                if pg_ref is not None else None
                            ),
                            mysql_local_col=my_nz["ordinary_zero_column"],
                            mysql_ref_col=(
                                my_ref["null_zero"]["ordinary_zero_column"]
                                if my_ref is not None else None
                            ),
                            pg_local_value=0,
                            pg_ref_value=0 if pg_ref is not None else None,
                            mysql_local_value=0,
                            mysql_ref_value=0 if my_ref is not None else None,
                        ),
                    }
                    h.record_stage(
                        pmp_cid,
                        "four_endpoint_diff",
                        "dual",
                        {"describe_summary": describe_summary, "diffs": pmp_diffs},
                        capability=CAPABILITY,
                    )
                    h.record_case(
                        pmp_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "pg_int4": pg_i4_res,
                            "pg_int8": pg_i8_res,
                            "mysql": my_res,
                            "pg_null_zero": pg_nz,
                            "mysql_null_zero": my_nz,
                            "four_endpoint_diffs": pmp_diffs,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(pmp_cid)

                    # ---------------------------------------------------------
                    # Business Case 2: Reverse Interleaved M -> P -> M + rebind stability
                    # ---------------------------------------------------------
                    mpm_cid = f"abs_bounds_exact_M_P_M_{mode_label}"
                    m_before_f53 = _eval_mysql_bound_single(
                        h, mysql_m, my_stmt_id, FLOAT53_PREC, f"{mpm_cid}.m1.pos_f53", is_local_tidb=True
                    )
                    m_before_i4min = _eval_mysql_bound_single(
                        h, mysql_m, my_stmt_id, INT4_MIN, f"{mpm_cid}.m1.int4_min", is_local_tidb=True, also_bind_int32=True
                    )
                    p_mid_i8_f53 = _eval_pg_bound_single(
                        h, pg_conn, ABS_PG_INT8_SPEC, "pg_catalog_cast", FLOAT53_PREC,
                        stmt_names["int8:pg_catalog_cast"], f"{mpm_cid}.p.i8_pos_f53",
                    )
                    p_mid_i8_i4min = _eval_pg_bound_single(
                        h, pg_conn, ABS_PG_INT8_SPEC, "unqualified", INT4_MIN,
                        stmt_names["int8:unqualified"], f"{mpm_cid}.p.i8_int4_min",
                    )
                    p_mid_i4_max = _eval_pg_bound_single(
                        h, pg_conn, ABS_PG_INT4_SPEC, "pg_catalog_cast", INT4_MAX,
                        stmt_names["int4:pg_catalog_cast"], f"{mpm_cid}.p.i4_max",
                    )
                    m_after_f53 = _eval_mysql_bound_single(
                        h, mysql_m, my_stmt_id, -FLOAT53_PREC, f"{mpm_cid}.m2.neg_f53", is_local_tidb=True
                    )
                    m_after_i4min = _eval_mysql_bound_single(
                        h, mysql_m, my_stmt_id, INT4_MIN, f"{mpm_cid}.m2.int4_min", is_local_tidb=True, also_bind_int32=True
                    )
                    h.check(
                        m_before_i4min["ordinary_column"] == m_after_i4min["ordinary_column"]
                        and m_before_i4min["prepared_column"] == m_after_i4min["prepared_column"]
                        and m_before_f53["expected"] == m_after_f53["expected"] == str(FLOAT53_PREC),
                        f"{mpm_cid}: MySQL bounds metadata/value drifted across PG interleave",
                    )
                    mpm_diff = abs_compare_four_endpoints(
                        h,
                        label=f"{mpm_cid}.m_p_m_float53_pos",
                        pg_local_field=p_mid_i8_f53["exec_params_binary_field"],
                        pg_ref_field=(
                            pg_ref["valid_bounds"]["int8:pg_catalog_cast"][str(FLOAT53_PREC)]["exec_params_binary_field"]
                            if pg_ref is not None else None
                        ),
                        mysql_local_col=m_after_i4min["ordinary_column"],
                        mysql_ref_col=(
                            my_ref["valid_bounds"][str(INT4_MIN)]["ordinary_column"]
                            if my_ref is not None else None
                        ),
                        pg_local_value=p_mid_i8_f53["expected_binary_hex"],
                        pg_ref_value=(
                            pg_ref["valid_bounds"]["int8:pg_catalog_cast"][str(FLOAT53_PREC)]["expected_binary_hex"]
                            if pg_ref is not None else None
                        ),
                        mysql_local_value=m_after_i4min["expected"],
                        mysql_ref_value=(
                            my_ref["valid_bounds"][str(INT4_MIN)]["expected"]
                            if my_ref is not None else None
                        ),
                    )
                    h.record_stage(mpm_cid, "reverse_interleave_diff", "dual", {"diff": mpm_diff}, capability=CAPABILITY)
                    h.record_case(
                        mpm_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "mysql_before_f53": m_before_f53,
                            "mysql_before_int4_min": m_before_i4min,
                            "pg_int8_f53": p_mid_i8_f53,
                            "pg_int8_int4_min": p_mid_i8_i4min,
                            "pg_int4_max": p_mid_i4_max,
                            "mysql_after_neg_f53": m_after_f53,
                            "mysql_after_int4_min": m_after_i4min,
                            "four_endpoint_diff": mpm_diff,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(mpm_cid)

                    # ---------------------------------------------------------
                    # Business Case 3: Domain diff (-2147483648 PG int4 22003 vs PG int8/MySQL +2147483648),
                    #                  int8_min cross-check, stage comparison, and tx/cross-entry recovery
                    # ---------------------------------------------------------
                    dom_cid = f"abs_bounds_domain_diff_and_recovery_{mode_label}"

                    # Stage A: PG int4 -2147483648 MUST overflow (22003) at const & bound stages
                    pg_i4_min_ovf = _eval_pg_overflow_stages_single_endpoint(
                        h, pg_conn, ABS_PG_INT4_SPEC, INT4_MIN, stmt_names, f"{dom_cid}.pg_int4_min"
                    )
                    # Stage B: Same -2147483648 on PG int8 MUST succeed (+2147483648)
                    pg_i8_int4_min_ok = _eval_pg_bound_single(
                        h, pg_conn, ABS_PG_INT8_SPEC, "pg_catalog_cast", INT4_MIN,
                        stmt_names["int8:pg_catalog_cast"], f"{dom_cid}.pg_int8_int4_min_ok",
                    )
                    # Stage C: Same -2147483648 on MySQL SIGNED MUST succeed (+2147483648)
                    my_int4_min_ok = _eval_mysql_bound_single(
                        h, mysql_m, my_stmt_id, INT4_MIN, f"{dom_cid}.mysql_int4_min_ok",
                        is_local_tidb=True, also_bind_int32=True,
                    )
                    h.check(
                        pg_i8_int4_min_ok["expected_text"] == my_int4_min_ok["expected"] == "2147483648",
                        f"{dom_cid}: PG int8 & MySQL SIGNED must both produce 2147483648 for INT4_MIN",
                    )

                    # Stage D: Cross-check int8 minimum (-9223372036854775808) overflows on BOTH PG and MySQL
                    pg_i8_min_ovf = _eval_pg_overflow_stages_single_endpoint(
                        h, pg_conn, ABS_PG_INT8_SPEC, INT8_MIN, stmt_names, f"{dom_cid}.pg_int8_min"
                    )
                    my_i8_min_ovf = _eval_mysql_int8_min_overflow(
                        h, mysql_m, my_stmt_id, f"{dom_cid}.mysql_int8_min", is_local_tidb=True
                    )

                    # Stage E: PG overflow inside explicit BEGIN -> E -> 25P02 -> MySQL unaffected (-2147483648 OK) -> ROLLBACK -> I -> PG recovers
                    h.pg_exec_ok(pg_conn, "BEGIN")
                    h.check(h.pg_tx_status(pg_conn) == "T", f"{dom_cid} tx must be T")
                    tx_ovf = abs_assert_pg_error_no_result(
                        h,
                        h.pg_exec(pg_conn, f"SELECT pg_catalog.abs(CAST(({INT4_MIN}) AS integer)) AS v"),
                        "22003",
                        actual_tx_status=h.pg_tx_status(pg_conn),
                        expected_tx_status="E",
                        context=f"{dom_cid}.tx_int4_min",
                    )
                    tx_aborted = abs_assert_pg_error_no_result(
                        h,
                        h.pg_exec(pg_conn, "SELECT abs((-1)::int4) AS v"),
                        "25P02",
                        actual_tx_status=h.pg_tx_status(pg_conn),
                        expected_tx_status="E",
                        context=f"{dom_cid}.tx_25P02",
                    )
                    my_during_abort = _eval_mysql_bound_single(
                        h, mysql_m, my_stmt_id, INT4_MIN, f"{dom_cid}.mysql_during_pg_E", is_local_tidb=True
                    )
                    h.pg_exec_ok(pg_conn, "ROLLBACK")
                    h.check(h.pg_tx_status(pg_conn) == "I", f"{dom_cid} tx after ROLLBACK")
                    pg_after_rb = h.pg_exec_ok(pg_conn, "SELECT abs((-19)::int4) AS v")
                    h.check(pg_after_rb["rows_text"] == [["19"]], f"{dom_cid} PG after ROLLBACK: {pg_after_rb}")
                    f_after_rb = abs_assert_pg_field(
                        h, pg_after_rb["fields"][0], "int4", expected_format=0, context=f"{dom_cid}.pg_after_rb"
                    )

                    # Compare error codes, SQLSTATEs, and const-fold stages against references
                    stage_comparison: dict[str, Any] = {
                        "local_pg_int4_min_ext_const_stage": {
                            s: pg_i4_min_ovf[s]["extended_const_stage"] for s in PG_STYLES
                        },
                        "local_pg_int8_min_ext_const_stage": {
                            s: pg_i8_min_ovf[s]["extended_const_stage"] for s in PG_STYLES
                        },
                        "local_mysql_int8_min_framing": {
                            "com_query": my_i8_min_ovf["com_query_error"]["error_framing"],
                            "com_stmt_execute": my_i8_min_ovf["com_stmt_error"]["error_framing"],
                        },
                    }
                    if pg_ref is not None:
                        stage_comparison["ref_pg_int4_min_ext_const_stage"] = {
                            s: pg_ref["int4_min_overflow"][s]["extended_const_stage"] for s in PG_STYLES
                        }
                        stage_comparison["ref_pg_int8_min_ext_const_stage"] = {
                            s: pg_ref["int8_min_overflow"][s]["extended_const_stage"] for s in PG_STYLES
                        }
                        for s in PG_STYLES:
                            h.check(
                                pg_i4_min_ovf[s]["simple_const_error"]["sqlstate"]
                                == pg_ref["int4_min_overflow"][s]["simple_const_error"]["sqlstate"]
                                == "22003",
                                f"{dom_cid} PG int4_min simple SQLSTATE ref mismatch",
                            )
                            h.check(
                                pg_i4_min_ovf[s]["prepared_bin_error"]["sqlstate"]
                                == pg_ref["int4_min_overflow"][s]["prepared_bin_error"]["sqlstate"]
                                == "22003",
                                f"{dom_cid} PG int4_min prepared_bin SQLSTATE ref mismatch",
                            )
                            h.check(
                                pg_i8_min_ovf[s]["simple_const_error"]["sqlstate"]
                                == pg_ref["int8_min_overflow"][s]["simple_const_error"]["sqlstate"]
                                == "22003",
                                f"{dom_cid} PG int8_min simple SQLSTATE ref mismatch",
                            )
                        h.check(
                            tx_ovf["sqlstate"] == pg_ref["tx_recovery"]["overflow"]["sqlstate"] == "22003"
                            and tx_aborted["sqlstate"] == pg_ref["tx_recovery"]["aborted"]["sqlstate"] == "25P02",
                            f"{dom_cid} PG tx recovery SQLSTATE ref mismatch",
                        )
                    if my_ref is not None:
                        stage_comparison["ref_mysql_int8_min_framing"] = {
                            "com_query": my_ref["int8_min_overflow"]["com_query_error"]["error_framing"],
                            "com_stmt_execute": my_ref["int8_min_overflow"]["com_stmt_error"]["error_framing"],
                        }
                        h.check(
                            my_int4_min_ok["expected"] == my_ref["valid_bounds"][str(INT4_MIN)]["expected"] == "2147483648",
                            f"{dom_cid} MySQL int4_min ref mismatch",
                        )
                        h.check(
                            my_i8_min_ovf["com_query_error"]["error_code"]
                            == my_ref["int8_min_overflow"]["com_query_error"]["error_code"]
                            == 1690
                            and my_i8_min_ovf["com_stmt_error"]["sqlstate"]
                            == my_ref["int8_min_overflow"]["com_stmt_error"]["sqlstate"]
                            == "22003",
                            f"{dom_cid} MySQL int8_min overflow ref mismatch",
                        )

                    dom_recovery_diff = abs_compare_four_endpoints(
                        h,
                        label=f"{dom_cid}.post_overflow_recovery",
                        pg_local_field=f_after_rb,
                        pg_ref_field=(
                            pg_ref["tx_recovery"]["recovered_field"] if pg_ref is not None else None
                        ),
                        mysql_local_col=my_i8_min_ovf["recovery_ord_column"],
                        mysql_ref_col=(
                            my_ref["int8_min_overflow"]["recovery_ord_column"] if my_ref is not None else None
                        ),
                        pg_local_value=pg_after_rb["rows_text"],
                        pg_ref_value=(
                            pg_ref["tx_recovery"]["recovered_rows"] if pg_ref is not None else None
                        ),
                        mysql_local_value=my_i8_min_ovf["recovery_ord_rows"],
                        mysql_ref_value=(
                            my_ref["int8_min_overflow"]["recovery_ord_rows"] if my_ref is not None else None
                        ),
                    )
                    h.record_stage(
                        dom_cid,
                        "domain_diff_and_stage_comparison",
                        "dual",
                        {"stage_comparison": stage_comparison, "recovery_diff": dom_recovery_diff},
                        capability=CAPABILITY,
                    )
                    h.record_case(
                        dom_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "pg_int4_min_overflow": pg_i4_min_ovf,
                            "pg_int8_int4_min_valid": pg_i8_int4_min_ok,
                            "mysql_int4_min_valid": my_int4_min_ok,
                            "pg_int8_min_overflow": pg_i8_min_ovf,
                            "mysql_int8_min_overflow": my_i8_min_ovf,
                            "tx_abort_recovery": {
                                "overflow": tx_ovf,
                                "aborted": tx_aborted,
                                "mysql_during_pg_E_expected": my_during_abort["expected"],
                                "pg_recovered_rows": pg_after_rb["rows_text"],
                                "pg_recovered_field": f_after_rb,
                            },
                            "stage_comparison": stage_comparison,
                            "recovery_diff": dom_recovery_diff,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(dom_cid)
                finally:
                    if h.pg_tx_status(pg_conn) in ("T", "E"):
                        h.pg_exec(pg_conn, "ROLLBACK")
                    for sname in stmt_names.values():
                        try:
                            h.pg_exec_ok(pg_conn, f"DEALLOCATE {sname}")
                        except Exception as err:
                            h.cleanup_errors.append(f"pg deallocate {sname}: {err}")
                    h.close_pg(pg_conn)

            # Raw PG wire v3.0 & v3.2: exact binary bounds payloads & BindComplete -> Execute 22003
            for ver, lbl in ((PROTOCOL_VERSION_30, "wire_3.0"), (PROTOCOL_VERSION_32, "wire_3.2")):
                wire_res = _run_raw_pg_wire_bounds_and_stage(h, ver, lbl, pg_ref)
                h.record_case(
                    f"abs_bounds_raw_pg_{lbl}",
                    wire_res,
                    category="probe",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=pg_ref is not None,
                    exact_reference_replayed=pg_ref_exact,
                    cleanup_verified=True,
                )

            # Raw MySQL wire probe: exact binary row payloads (0x00 0x00 + <q int64) vs MySQL ref
            mysql_wire_conn = h.open_mysql(database=db_d)
            try:
                my_wire_local = _probe_mysql_wire_bounds_binary(h, mysql_wire_conn, "local.mysql.wire")
            finally:
                h.close_mysql(mysql_wire_conn)
            if my_ref is not None:
                for k, local_hex in my_wire_local["binary_row_hex"].items():
                    ref_hex = my_ref["wire_binary"]["binary_row_hex"][k]
                    h.check(
                        local_hex == ref_hex,
                        f"MySQL wire binary payload mismatch for {k}: local={local_hex} ref={ref_hex}",
                    )
            h.record_case(
                "abs_bounds_mysql_wire_binary",
                {
                    "local": my_wire_local,
                    "ref_binary_row_hex": (
                        my_ref["wire_binary"]["binary_row_hex"] if my_ref is not None else None
                    ),
                },
                category="probe",
                capability=CAPABILITY,
                dialect="mysql",
                local_passed=True,
                reference_replayed=my_ref is not None,
                exact_reference_replayed=my_ref is not None,
                cleanup_verified=True,
            )

            # Final snapshot & independent observer verification
            after_snap = _capture_snapshot_and_mapping(h, pg_init, mysql_m)
            for stable_key in ("pg_d_rows", "mysql_d_rows", "mysql_e_rows", "catalog_rows"):
                h.check(
                    after_snap[stable_key] == before_snap[stable_key],
                    f"snapshot side effect in {stable_key}: before={before_snap[stable_key]} after={after_snap[stable_key]}",
                )
            h.check(
                after_snap["pg_session"]["search_path"] == before_snap["pg_session"]["search_path"]
                and after_snap["pg_session"]["current_user"] == before_snap["pg_session"]["current_user"]
                and after_snap["mysql_session"]["sql_mode"] == before_snap["mysql_session"]["sql_mode"],
                "session state drifted during ABS bounds execution",
            )
            indep_clean = _verify_independent_clean_state(h)
            h.mark_cleanup_verified(business_case_ids)
            h.record_case(
                "abs_bounds_final_clean_state",
                {"after_snapshot": after_snap, "independent_observers": indep_clean},
                category="cleanup",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=True,
                cleanup_verified=True,
            )
        finally:
            try:
                mysql_m.stmt_close(my_stmt_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql_stmt_close: {err}")

    print(
        json.dumps(
            {
                "task_id": "pg20_15_abs_bounds",
                "passed": len(h.passed_cases),
                "unique": len(set(h.passed_cases)),
                "business_unique": len(business_case_ids),
                "assertion_count": h.assertion_count,
                "unverified": h.unverified,
            },
            ensure_ascii=False,
        ),
        flush=True,
    )


if __name__ == "__main__":
    main()
