# Copyright 2026 AsterSQL.
"""Task 13: ABS ordinary values (-1, 0, 1) and dual-entry wire/result description.

Verifies `FUNC-ID-ABS` on the same AsterSQL Server across PostgreSQL and MySQL entries:
- PG `int4` (OID 23, size 4, typmod -1, table 0, attribute 0) and `int8` (OID 20, size 8,
  typmod -1, table 0, attribute 0) for BOTH unqualified (`abs(...)`) and schema-qualified
  ISO CAST (`pg_catalog.abs(CAST(... AS integer|bigint))`) across Simple, `PQexecParams`,
  `PQprepare`/`PQdescribePrepared`/`PQexecPrepared` (including rebind cycles), and RawPgWire
  in text (`format=0`) and binary (`format=1`) modes across `default`/`3.0`/`3.2`.
- MySQL `SELECT ABS(CAST(<val> AS SIGNED)) AS v` (`COM_QUERY`) and
  `SELECT ABS(CAST(? AS SIGNED)) AS v` (`COM_STMT_PREPARE`/`COM_STMT_EXECUTE` with rebind
  cycles), verifying `type_code == 8` (`MYSQL_TYPE_LONGLONG`), `(flags & MYSQL_UNSIGNED_FLAG) == 0`,
  `charset == 63`, `length > 0`, `decimals == 0`, `warnings == 0`, and empty `SHOW WARNINGS`.
- Interleaved `P -> M -> P` and reverse `M -> P -> M` orders for `(-1, 0, 1) -> (1, 0, 1)`.
- NULL, zero-row (`WHERE 1=0`), and error description retention & recovery across both entries.
- Full 4-endpoint (local PG, ref PG, local MySQL, ref MySQL) field-by-field comparison using
  the shared ABS helpers in `pg20_coexist_common.py`, plus independent cleanup verification.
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
    MYSQL_TYPE_LONGLONG,
    OID_INT4,
    OID_INT8,
    PGRES_COMMAND_OK,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
    MysqlWireClient,
    RawPgWire,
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

CAPABILITY = "FUNC-ID-ABS.ordinary_values_and_dual_description"
VALUES: tuple[int, ...] = (-1, 0, 1)
REBIND_SEQUENCE: tuple[int, ...] = (-1, 0, 1, -1)
PG_SPECS: tuple[dict[str, Any], ...] = (ABS_PG_INT4_SPEC, ABS_PG_INT8_SPEC)
PG_STYLES: tuple[str, ...] = ("unqualified", "pg_catalog_cast")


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


def _eval_pg_abs_single(
    h: CoexistHarness,
    pg_conn: Any,
    spec: dict[str, Any],
    style: str,
    val: int,
    stmt_name: str,
    context_prefix: str,
) -> dict[str, Any]:
    """Execute PG ABS via Simple, PQexecParams (text+bin), and PQexecPrepared (text+bin)."""
    tname = spec["type_name"]
    oid = spec["oid"]
    exp_text = abs_pg_expected_cell(tname, val, 0)
    exp_bin = abs_pg_expected_cell(tname, val, 1)

    # 1. Simple explicit CAST literal
    simple_sql = _pg_literal_sql(style, spec, val)
    obs_s = h.pg_exec_ok(pg_conn, simple_sql)
    h.check(obs_s["status"] == PGRES_TUPLES_OK, f"{context_prefix} simple status: {obs_s}")
    h.check(obs_s["rows_text"] == [[exp_text]], f"{context_prefix} simple rows: {obs_s}")
    h.check(len(obs_s["fields"]) == 1, f"{context_prefix} simple nfields: {obs_s}")
    f_simple = abs_assert_pg_field(
        h, obs_s["fields"][0], tname, expected_format=0, context=f"{context_prefix}.simple"
    )

    # 2. Extended PQexecParams text & binary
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
        f"{context_prefix} exec_params text: {obs_et}",
    )
    f_ext_text = abs_assert_pg_field(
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
        f"{context_prefix} exec_params binary: {obs_eb}",
    )
    f_ext_bin = abs_assert_pg_field(
        h, obs_eb["fields"][0], tname, expected_format=1, context=f"{context_prefix}.exec_params_bin"
    )

    # 3. Prepared PQexecPrepared text & binary
    obs_pt = h.pg_exec_prepared(
        pg_conn,
        stmt_name,
        param_values=[abs_pg_encode_param(tname, val, 0)],
        param_formats=[0],
        result_format=0,
    )
    h.check(
        obs_pt["status"] == PGRES_TUPLES_OK and obs_pt["rows_text"] == [[exp_text]],
        f"{context_prefix} exec_prepared text: {obs_pt}",
    )
    f_prep_text = abs_assert_pg_field(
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
        f"{context_prefix} exec_prepared binary: {obs_pb}",
    )
    f_prep_bin = abs_assert_pg_field(
        h, obs_pb["fields"][0], tname, expected_format=1, context=f"{context_prefix}.exec_prep_bin"
    )

    h.check(h.pg_tx_status(pg_conn) == "I", f"{context_prefix} tx_status after PG ABS")
    return {
        "type": tname,
        "style": style,
        "input": val,
        "expected_text": exp_text,
        "expected_binary_hex": exp_bin,
        "simple_sql": simple_sql,
        "param_sql": param_sql,
        "simple_command": obs_s["command"],
        "simple_field": f_simple,
        "exec_params_text_field": f_ext_text,
        "exec_params_binary_field": f_ext_bin,
        "exec_prepared_text_field": f_prep_text,
        "exec_prepared_binary_field": f_prep_bin,
    }


def _eval_mysql_abs_single(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    stmt_id: int,
    val: int,
    context_prefix: str,
    *,
    is_local_tidb: bool = True,
) -> dict[str, Any]:
    """Execute MySQL ABS via COM_QUERY and COM_STMT_EXECUTE, checking full ColumnDefinition41 & warnings."""
    expected_str = str(abs(val))

    ord_sql = f"SELECT ABS(CAST({val} AS SIGNED)) AS v"
    res_o = h.mysql_ok(mysql_conn, ord_sql)
    h.check(res_o["rows"] == [[expected_str]], f"{context_prefix} MySQL COM_QUERY rows: {res_o}")
    h.check(len(res_o["columns"]) == 1, f"{context_prefix} MySQL COM_QUERY ncols: {res_o}")
    warn_rows_o = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_ord = abs_assert_mysql_column(
        h,
        res_o["columns"][0],
        warnings=res_o["warnings"],
        show_warnings_rows=warn_rows_o,
        context=f"{context_prefix}.com_query",
    )

    res_p = mysql_conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONGLONG, val)])
    h.check(
        res_p["ok"] and res_p["rows"] == [[expected_str]],
        f"{context_prefix} MySQL COM_STMT_EXECUTE rows: {res_p}",
    )
    h.check(len(res_p["columns"]) == 1, f"{context_prefix} MySQL COM_STMT_EXECUTE ncols: {res_p}")
    warn_rows_p = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_prep = abs_assert_mysql_column(
        h,
        res_p["columns"][0],
        warnings=res_p["warnings"],
        show_warnings_rows=warn_rows_p,
        allow_tidb_plan_cache_skip_warning=is_local_tidb,
        context=f"{context_prefix}.com_stmt_execute",
    )

    return {
        "input": val,
        "expected": expected_str,
        "ordinary_sql": ord_sql,
        "ordinary_column": c_ord,
        "ordinary_warnings": res_o["warnings"],
        "ordinary_show_warnings": warn_rows_o,
        "ordinary_status_flags": res_o["status_flags"],
        "prepared_column": c_prep,
        "prepared_warnings": res_p["warnings"],
        "prepared_show_warnings": warn_rows_p,
        "prepared_status_flags": res_p["status_flags"],
    }


def _eval_pg_null_zero_error(
    h: CoexistHarness, pg_conn: Any, context_prefix: str
) -> dict[str, Any]:
    """Verify PG ABS NULL row, zero-row (WHERE 1=0), and error (arity 0) descriptions + recovery."""
    out: dict[str, Any] = {"null": {}, "zero_row": {}, "error": {}}
    for spec in PG_SPECS:
        tname = spec["type_name"]
        oid = spec["oid"]
        for style in PG_STYLES:
            key = f"{tname}:{style}"
            # Literal NULL -> 1 row [None] with full field description
            obs_ln = h.pg_exec_ok(pg_conn, _pg_literal_sql(style, spec, None))
            h.check(obs_ln["rows_text"] == [[None]] and obs_ln["rows"] == [[None]], f"{context_prefix} {key} literal NULL: {obs_ln}")
            f_ln = abs_assert_pg_field(h, obs_ln["fields"][0], tname, expected_format=0, context=f"{context_prefix}.{key}.lit_null")

            # Parameterized NULL text & binary
            p_sql = _pg_param_sql(style, spec)
            obs_pn_t = h.pg_exec_params(
                pg_conn, p_sql, param_types=[oid], param_values=[None], param_formats=[0], result_format=0
            )
            h.check(
                obs_pn_t["status"] == PGRES_TUPLES_OK and obs_pn_t["rows_text"] == [[None]],
                f"{context_prefix} {key} param NULL text: {obs_pn_t}",
            )
            f_pn_t = abs_assert_pg_field(h, obs_pn_t["fields"][0], tname, expected_format=0, context=f"{context_prefix}.{key}.param_null_t")

            obs_pn_b = h.pg_exec_params(
                pg_conn, p_sql, param_types=[oid], param_values=[None], param_formats=[1], result_format=1
            )
            h.check(
                obs_pn_b["status"] == PGRES_TUPLES_OK and obs_pn_b["rows"] == [[None]],
                f"{context_prefix} {key} param NULL bin: {obs_pn_b}",
            )
            f_pn_b = abs_assert_pg_field(h, obs_pn_b["fields"][0], tname, expected_format=1, context=f"{context_prefix}.{key}.param_null_b")
            out["null"][key] = {
                "literal_field": f_ln,
                "param_text_field": f_pn_t,
                "param_binary_field": f_pn_b,
                "rows_text": obs_ln["rows_text"],
            }

            # Zero-row WHERE 1=0 (literal + parameterized text & binary)
            obs_lz = h.pg_exec_ok(pg_conn, _pg_literal_sql(style, spec, -1, zero_row=True))
            h.check(obs_lz["rows_text"] == [] and obs_lz["rows"] == [], f"{context_prefix} {key} zero literal: {obs_lz}")
            f_lz = abs_assert_pg_field(h, obs_lz["fields"][0], tname, expected_format=0, context=f"{context_prefix}.{key}.lit_zero")

            z_sql = _pg_param_sql(style, spec, zero_row=True)
            obs_pz_b = h.pg_exec_params(
                pg_conn,
                z_sql,
                param_types=[oid],
                param_values=[abs_pg_encode_param(tname, -1, 1)],
                param_formats=[1],
                result_format=1,
            )
            h.check(
                obs_pz_b["status"] == PGRES_TUPLES_OK and obs_pz_b["rows"] == [],
                f"{context_prefix} {key} zero param bin: {obs_pz_b}",
            )
            f_pz_b = abs_assert_pg_field(h, obs_pz_b["fields"][0], tname, expected_format=1, context=f"{context_prefix}.{key}.param_zero_b")
            out["zero_row"][key] = {
                "literal_field": f_lz,
                "param_binary_field": f_pz_b,
                "row_count": 0,
            }

    # Error description: abs() arity 0 -> 42883, zero fields/rows, tx stays 'I', immediate recovery
    err_obs = h.pg_exec(pg_conn, "SELECT abs() AS v")
    err_info = abs_assert_pg_error_no_result(
        h,
        err_obs,
        "42883",
        actual_tx_status=h.pg_tx_status(pg_conn),
        expected_tx_status="I",
        context=f"{context_prefix}.arity_error",
    )
    rec_obs = h.pg_exec_ok(pg_conn, "SELECT pg_catalog.abs(CAST((-1) AS integer)) AS v")
    h.check(rec_obs["rows_text"] == [["1"]], f"{context_prefix} PG recovery after error: {rec_obs}")
    f_rec = abs_assert_pg_field(h, rec_obs["fields"][0], "int4", expected_format=0, context=f"{context_prefix}.recovery")
    out["error"] = {"arity_zero": err_info, "recovery_field": f_rec, "recovery_rows": rec_obs["rows_text"]}
    return out


def _eval_mysql_null_zero_error(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    stmt_id: int,
    context_prefix: str,
    *,
    is_local_tidb: bool = True,
) -> dict[str, Any]:
    """Verify MySQL ABS NULL row, zero-row (WHERE 1=0), and error (arity 0) descriptions + recovery."""
    # Literal & prepared NULL
    ord_n = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(NULL AS SIGNED)) AS v")
    h.check(ord_n["rows"] == [[None]], f"{context_prefix} MySQL literal NULL: {ord_n}")
    ord_n_warn = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_ord_n = abs_assert_mysql_column(
        h, ord_n["columns"][0], warnings=ord_n["warnings"], show_warnings_rows=ord_n_warn, context=f"{context_prefix}.lit_null"
    )

    prep_n = mysql_conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONGLONG, None)])
    h.check(prep_n["ok"] and prep_n["rows"] == [[None]], f"{context_prefix} MySQL prepared NULL: {prep_n}")
    prep_n_warn = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_prep_n = abs_assert_mysql_column(
        h,
        prep_n["columns"][0],
        warnings=prep_n["warnings"],
        show_warnings_rows=prep_n_warn,
        allow_tidb_plan_cache_skip_warning=is_local_tidb,
        context=f"{context_prefix}.prep_null",
    )

    # Zero-row WHERE 1=0 (ordinary & prepared)
    ord_z = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(-1 AS SIGNED)) AS v WHERE 1=0")
    h.check(ord_z["rows"] == [], f"{context_prefix} MySQL literal zero-row: {ord_z}")
    ord_z_warn = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_ord_z = abs_assert_mysql_column(
        h, ord_z["columns"][0], warnings=ord_z["warnings"], show_warnings_rows=ord_z_warn, context=f"{context_prefix}.lit_zero"
    )

    prep_z_handle = mysql_conn.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v WHERE 1=0")
    h.check(prep_z_handle["ok"] and prep_z_handle["num_columns"] == 1, f"{context_prefix} MySQL prepare zero-row: {prep_z_handle}")
    c_prep_z_desc = abs_assert_mysql_column(h, prep_z_handle["column_defs"][0], context=f"{context_prefix}.prep_zero_desc")
    try:
        ex_z = mysql_conn.stmt_execute(prep_z_handle["stmt_id"], [(MYSQL_TYPE_LONGLONG, -1)])
        h.check(ex_z["ok"] and ex_z["rows"] == [], f"{context_prefix} MySQL exec zero-row: {ex_z}")
        ex_z_warn = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        c_prep_z_exec = abs_assert_mysql_column(
            h,
            ex_z["columns"][0],
            warnings=ex_z["warnings"],
            show_warnings_rows=ex_z_warn,
            allow_tidb_plan_cache_skip_warning=is_local_tidb,
            context=f"{context_prefix}.prep_zero_exec",
        )
    finally:
        mysql_conn.stmt_close(prep_z_handle["stmt_id"])

    # Error description: ABS() arity 0 -> 1582 / 42000, zero columns/rows, immediate recovery
    err_res = mysql_conn.query("SELECT ABS() AS v")
    err_info = abs_assert_mysql_error_no_result(
        h, err_res, 1582, "42000", context=f"{context_prefix}.arity_error"
    )
    rec_res = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(-1 AS SIGNED)) AS v")
    h.check(rec_res["rows"] == [["1"]], f"{context_prefix} MySQL recovery after error: {rec_res}")
    rec_warn = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_rec = abs_assert_mysql_column(
        h, rec_res["columns"][0], warnings=rec_res["warnings"], show_warnings_rows=rec_warn, context=f"{context_prefix}.recovery"
    )

    return {
        "null": {
            "ordinary_column": c_ord_n,
            "ordinary_warnings": ord_n["warnings"],
            "prepared_column": c_prep_n,
            "prepared_warnings": prep_n["warnings"],
            "prepared_show_warnings": prep_n_warn,
            "rows": ord_n["rows"],
        },
        "zero_row": {
            "ordinary_column": c_ord_z,
            "ordinary_warnings": ord_z["warnings"],
            "prepared_describe_column": c_prep_z_desc,
            "prepared_execute_column": c_prep_z_exec,
            "prepared_warnings": ex_z["warnings"],
            "prepared_show_warnings": ex_z_warn,
            "row_count": 0,
        },
        "error": {
            "arity_zero": err_info,
            "recovery_column": c_rec,
            "recovery_rows": rec_res["rows"],
        },
    }


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay the full PG ABS value/style/format/NULL/zero-row/error matrix on PG18_REFERENCE_DSN."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    ref_data: dict[str, Any] = {"describe": {}, "values": {}, "null_zero_error": {}}
    stmts_to_dealloc: list[str] = []
    try:
        for spec in PG_SPECS:
            tname = spec["type_name"]
            oid = spec["oid"]
            for style in PG_STYLES:
                key = f"{tname}:{style}"
                sname = f"ref_abs_{tname}_{style}"
                p = h.pg_prepare(pg_ref, sname, _pg_param_sql(style, spec), [oid])
                h.check(p["status"] == PGRES_COMMAND_OK, f"PG ref prepare {key}: {p}")
                stmts_to_dealloc.append(sname)
                d = h.pg_describe_prepared(pg_ref, sname)
                h.check(d["status"] == PGRES_COMMAND_OK and len(d["fields"]) == 1, f"PG ref describe {key}: {d}")
                ref_data["describe"][key] = abs_assert_pg_field(
                    h, d["fields"][0], tname, expected_format=0, context=f"pg_ref.describe.{key}"
                )
                ref_data["values"][key] = {}
                for val in REBIND_SEQUENCE:
                    res = _eval_pg_abs_single(h, pg_ref, spec, style, val, sname, f"pg_ref.{key}.{val}")
                    ref_data["values"][key][str(val)] = res

        ref_data["null_zero_error"] = _eval_pg_null_zero_error(h, pg_ref, "pg_ref.nze")

        exact_pg = h.mark_pg_reference_replayed("abs_values_pg_reference_replay")
        h.record_stage(
            "abs_values_reference",
            "pg_reference_replay",
            "pg",
            {
                "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
                "exact_target_180006": exact_pg,
                "describe": ref_data["describe"],
                "null_zero_error": ref_data["null_zero_error"],
            },
            capability=CAPABILITY,
        )
        return ref_data, exact_pg
    finally:
        for sname in stmts_to_dealloc:
            try:
                h.pg_exec(pg_ref, f"DEALLOCATE {sname}")
            except Exception as err:
                h.cleanup_errors.append(f"pg_ref deallocate {sname}: {err}")
        h.close_pg(pg_ref)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay the full MySQL ABS ordinary/prepared/NULL/zero-row/error matrix on MYSQL8_REFERENCE."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None

    ref_id: int | None = None
    try:
        prep = my_ref.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v")
        h.check(
            prep["ok"] and prep["num_params"] == 1 and prep["num_columns"] == 1,
            f"MySQL ref prepare: {prep}",
        )
        ref_id = prep["stmt_id"]
        prep_col = abs_assert_mysql_column(h, prep["column_defs"][0], context="mysql_ref.prepare_desc")

        values_map: dict[str, Any] = {}
        for val in REBIND_SEQUENCE:
            values_map[str(val)] = _eval_mysql_abs_single(
                h, my_ref, ref_id, val, f"mysql_ref.{val}", is_local_tidb=False
            )

        nze = _eval_mysql_null_zero_error(h, my_ref, ref_id, "mysql_ref.nze", is_local_tidb=False)
        h.mark_mysql_reference_replayed("abs_values_mysql_reference_replay")

        ref_data = {
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "prepare_column": prep_col,
            "values": values_map,
            "null_zero_error": nze,
        }
        h.record_stage(
            "abs_values_reference",
            "mysql_reference_replay",
            "mysql",
            {
                "version": ref_data["version"],
                "prepare_column": prep_col,
                "null_zero_error": nze,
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


def _run_raw_pg_wire_abs(
    h: CoexistHarness,
    version: int,
    label: str,
    pg_ref: dict[str, Any] | None,
) -> dict[str, Any]:
    """Verify RawPgWire ParameterDescription + Statement/Portal RowDescription + DataRow bytes."""
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    checked: list[dict[str, Any]] = []
    try:
        for spec in PG_SPECS:
            tname = spec["type_name"]
            oid = spec["oid"]
            pack_fmt = spec["pack_fmt"]
            for style in PG_STYLES:
                key = f"{tname}:{style}"
                sql = _pg_param_sql(style, spec)
                wire.send_msg(b"P", build_parse("", sql, [oid]))
                wire.send_msg(b"D", build_describe("S", ""))
                wire.send_msg(b"S", b"")
                desc_msgs = wire.read_until_ready()
                h.check(not any(t == b"E" for t, _ in desc_msgs), f"{label} {key} describe err: {desc_msgs}")
                pdesc = parse_param_desc(next(b for t, b in desc_msgs if t == b"t"))
                h.check(pdesc == [oid], f"{label} {key} param_desc: {pdesc}")
                rdesc = parse_row_desc(next(b for t, b in desc_msgs if t == b"T"))
                h.check(len(rdesc) == 1, f"{label} {key} row_desc len: {rdesc}")
                stmt_field = abs_assert_pg_field(
                    h, rdesc[0], tname, expected_format=0, context=f"{label}.{key}.stmt_desc"
                )
                ref_desc_field = pg_ref["describe"][key] if pg_ref is not None else None
                stmt_diff = abs_compare_pg_field_with_ref(
                    h, stmt_field, ref_desc_field, label=f"{label}.{key}.stmt_desc"
                )

                portal_diffs: list[dict[str, Any]] = []
                for fmt in (0, 1):
                    for val in (*VALUES, None):
                        raw_param = abs_pg_encode_param(tname, val, fmt)
                        wire.send_msg(b"B", build_bind("", "", [fmt], [raw_param], [fmt]))
                        wire.send_msg(b"D", build_describe("P", ""))
                        wire.send_msg(b"E", build_execute("", 0))
                        wire.send_msg(b"S", b"")
                        msgs = wire.read_until_ready()
                        h.check(not any(t == b"E" for t, _ in msgs), f"{label} {key} exec err: {msgs}")
                        p_rdesc = parse_row_desc(next(b for t, b in msgs if t == b"T"))
                        portal_field = abs_assert_pg_field(
                            h,
                            p_rdesc[0],
                            tname,
                            expected_format=fmt,
                            context=f"{label}.{key}.portal_f{fmt}_v{val}",
                        )
                        rows = [parse_data_row(b) for t, b in msgs if t == b"D"]
                        if val is None:
                            expected_raw: bytes | None = None
                        elif fmt == 0:
                            expected_raw = str(abs(val)).encode("utf-8")
                        else:
                            expected_raw = struct.pack(pack_fmt, abs(val))
                        h.check(rows == [[expected_raw]], f"{label} {key} fmt={fmt} val={val} rows={rows}")
                        if val == -1:
                            ref_p = (
                                pg_ref["values"][key]["-1"][
                                    "exec_prepared_text_field" if fmt == 0 else "exec_prepared_binary_field"
                                ]
                                if pg_ref is not None
                                else None
                            )
                            portal_diffs.append(
                                abs_compare_pg_field_with_ref(
                                    h, portal_field, ref_p, label=f"{label}.{key}.portal_f{fmt}"
                                )
                            )

                # Zero-row WHERE 1=0 on RawPgWire: RowDescription present, zero DataRow frames
                z_sql = _pg_param_sql(style, spec, zero_row=True)
                wire.send_msg(b"P", build_parse("z_abs", z_sql, [oid]))
                wire.send_msg(b"B", build_bind("", "z_abs", [1], [struct.pack(pack_fmt, -1)], [1]))
                wire.send_msg(b"D", build_describe("P", ""))
                wire.send_msg(b"E", build_execute("", 0))
                wire.send_msg(b"C", build_close("S", "z_abs"))
                wire.send_msg(b"S", b"")
                z_msgs = wire.read_until_ready()
                h.check(not any(t == b"E" for t, _ in z_msgs), f"{label} {key} zero err: {z_msgs}")
                z_rdesc = parse_row_desc(next(b for t, b in z_msgs if t == b"T"))
                z_field = abs_assert_pg_field(
                    h, z_rdesc[0], tname, expected_format=1, context=f"{label}.{key}.zero_bin"
                )
                h.check(not any(t == b"D" for t, _ in z_msgs), f"{label} {key} zero must have no DataRow")

                # Error framing on RawPgWire: abs() -> only E + Z('I'), no T or D
                wire.send_msg(b"Q", b"SELECT abs() AS v\x00")
                e_msgs = wire.read_until_ready()
                h.check([t for t, _ in e_msgs] == [b"E", b"Z"], f"{label} error tags: {e_msgs}")
                ef = parse_error_fields(e_msgs[0][1])
                h.check(ef.get("C") == "42883" and e_msgs[1] == (b"Z", b"I"), f"{label} err fields: {ef}")

                checked.append(
                    {
                        "key": key,
                        "param_oids": pdesc,
                        "stmt_row_desc": stmt_field,
                        "stmt_ref_diff": stmt_diff,
                        "portal_ref_diffs": portal_diffs,
                        "zero_row_bin_field": z_field,
                        "arity_error_sqlstate": ef.get("C", ""),
                    }
                )
        return {"wire_version": label, "checked": checked}
    finally:
        h.close_pg_wire(wire)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_13_abs_values", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        mysql_m = h.open_mysql(database=db_d)
        pg_init = h.open_pg(dbname=db_d)
        h.configure_rc_isolation(pg_init, mysql_m)

        before_snap = _capture_snapshot_and_mapping(h, pg_init, mysql_m)
        h.record_case(
            "abs_values_identity_and_initial_snapshot",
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
            f"MySQL prepare failed: {prep_m}",
        )
        my_stmt_id = prep_m["stmt_id"]
        my_prep_col = abs_assert_mysql_column(h, prep_m["column_defs"][0], context="local.mysql.prepare_desc")
        my_prep_diff = abs_compare_mysql_column_with_ref(
            h,
            my_prep_col,
            my_ref["prepare_column"] if my_ref is not None else None,
            label="local.mysql.prepare_desc",
        )
        h.record_stage(
            "abs_values_mysql_prepare",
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
                try:
                    # Prepare & Describe all 4 PG signatures (int4/int8 x unqualified/pg_catalog_cast)
                    describe_summary: dict[str, Any] = {}
                    for spec in PG_SPECS:
                        tname = spec["type_name"]
                        oid = spec["oid"]
                        for style in PG_STYLES:
                            key = f"{tname}:{style}"
                            sname = f"abs_v_{tname}_{style}"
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
                    # Business Case 1: Interleaved P -> M -> P + rebind cycle
                    # ---------------------------------------------------------
                    pmp_cid = f"abs_values_P_M_P_{mode_label}"
                    pmp_steps: list[dict[str, Any]] = []
                    for step_idx, val in enumerate(REBIND_SEQUENCE):
                        p_i4_unq = _eval_pg_abs_single(
                            h, pg_conn, ABS_PG_INT4_SPEC, "unqualified", val, stmt_names["int4:unqualified"],
                            f"{pmp_cid}.s{step_idx}.i4_unq",
                        )
                        p_i4_cat = _eval_pg_abs_single(
                            h, pg_conn, ABS_PG_INT4_SPEC, "pg_catalog_cast", val, stmt_names["int4:pg_catalog_cast"],
                            f"{pmp_cid}.s{step_idx}.i4_cat",
                        )
                        m_mid = _eval_mysql_abs_single(
                            h, mysql_m, my_stmt_id, val, f"{pmp_cid}.s{step_idx}.mysql"
                        )
                        p_i8_unq = _eval_pg_abs_single(
                            h, pg_conn, ABS_PG_INT8_SPEC, "unqualified", val, stmt_names["int8:unqualified"],
                            f"{pmp_cid}.s{step_idx}.i8_unq",
                        )
                        p_i8_cat = _eval_pg_abs_single(
                            h, pg_conn, ABS_PG_INT8_SPEC, "pg_catalog_cast", val, stmt_names["int8:pg_catalog_cast"],
                            f"{pmp_cid}.s{step_idx}.i8_cat",
                        )
                        # Cross-dialect math equivalence on ordinary values (-1, 0, 1) -> (1, 0, 1)
                        h.check(
                            p_i4_unq["expected_text"]
                            == p_i4_cat["expected_text"]
                            == p_i8_unq["expected_text"]
                            == p_i8_cat["expected_text"]
                            == m_mid["expected"]
                            == str(abs(val)),
                            f"{pmp_cid} value mismatch at val={val}",
                        )
                        # 4-endpoint field-by-field comparison
                        ref_my_v = my_ref["values"][str(val)] if my_ref is not None else None
                        four_diffs = {
                            "int4_unqualified_text": abs_compare_four_endpoints(
                                h,
                                label=f"{pmp_cid}.s{step_idx}.int4_unq_text",
                                pg_local_field=p_i4_unq["simple_field"],
                                pg_ref_field=(
                                    pg_ref["values"]["int4:unqualified"][str(val)]["simple_field"]
                                    if pg_ref is not None
                                    else None
                                ),
                                mysql_local_col=m_mid["ordinary_column"],
                                mysql_ref_col=ref_my_v["ordinary_column"] if ref_my_v is not None else None,
                                mysql_local_warnings=m_mid["ordinary_warnings"],
                                mysql_ref_warnings=ref_my_v["ordinary_warnings"] if ref_my_v is not None else 0,
                                pg_local_value=p_i4_unq["expected_text"],
                                pg_ref_value=(
                                    pg_ref["values"]["int4:unqualified"][str(val)]["expected_text"]
                                    if pg_ref is not None
                                    else None
                                ),
                                mysql_local_value=m_mid["expected"],
                                mysql_ref_value=ref_my_v["expected"] if ref_my_v is not None else None,
                            ),
                            "int4_pg_catalog_binary": abs_compare_four_endpoints(
                                h,
                                label=f"{pmp_cid}.s{step_idx}.int4_cat_bin",
                                pg_local_field=p_i4_cat["exec_prepared_binary_field"],
                                pg_ref_field=(
                                    pg_ref["values"]["int4:pg_catalog_cast"][str(val)]["exec_prepared_binary_field"]
                                    if pg_ref is not None
                                    else None
                                ),
                                mysql_local_col=m_mid["prepared_column"],
                                mysql_ref_col=ref_my_v["prepared_column"] if ref_my_v is not None else None,
                                mysql_local_warnings=m_mid["prepared_warnings"],
                                mysql_ref_warnings=ref_my_v["prepared_warnings"] if ref_my_v is not None else 0,
                                mysql_local_show_warnings=m_mid["prepared_show_warnings"],
                                allow_tidb_plan_cache_skip_warning=True,
                                pg_local_value=p_i4_cat["expected_binary_hex"],
                                pg_ref_value=(
                                    pg_ref["values"]["int4:pg_catalog_cast"][str(val)]["expected_binary_hex"]
                                    if pg_ref is not None
                                    else None
                                ),
                                mysql_local_value=m_mid["expected"],
                                mysql_ref_value=ref_my_v["expected"] if ref_my_v is not None else None,
                            ),
                            "int8_unqualified_text": abs_compare_four_endpoints(
                                h,
                                label=f"{pmp_cid}.s{step_idx}.int8_unq_text",
                                pg_local_field=p_i8_unq["simple_field"],
                                pg_ref_field=(
                                    pg_ref["values"]["int8:unqualified"][str(val)]["simple_field"]
                                    if pg_ref is not None
                                    else None
                                ),
                                pg_local_value=p_i8_unq["expected_text"],
                                pg_ref_value=(
                                    pg_ref["values"]["int8:unqualified"][str(val)]["expected_text"]
                                    if pg_ref is not None
                                    else None
                                ),
                            ),
                            "int8_pg_catalog_binary": abs_compare_four_endpoints(
                                h,
                                label=f"{pmp_cid}.s{step_idx}.int8_cat_bin",
                                pg_local_field=p_i8_cat["exec_prepared_binary_field"],
                                pg_ref_field=(
                                    pg_ref["values"]["int8:pg_catalog_cast"][str(val)]["exec_prepared_binary_field"]
                                    if pg_ref is not None
                                    else None
                                ),
                                pg_local_value=p_i8_cat["expected_binary_hex"],
                                pg_ref_value=(
                                    pg_ref["values"]["int8:pg_catalog_cast"][str(val)]["expected_binary_hex"]
                                    if pg_ref is not None
                                    else None
                                ),
                            ),
                        }
                        step_rec = {
                            "step": step_idx,
                            "val": val,
                            "pg_int4_unqualified": p_i4_unq,
                            "pg_int4_pg_catalog": p_i4_cat,
                            "mysql": m_mid,
                            "pg_int8_unqualified": p_i8_unq,
                            "pg_int8_pg_catalog": p_i8_cat,
                            "four_endpoint_diff": four_diffs,
                        }
                        pmp_steps.append(step_rec)
                        h.record_stage(
                            pmp_cid,
                            f"step_{step_idx}_val_{val}",
                            "dual",
                            {"val": val, "four_endpoint_diff": four_diffs},
                            capability=CAPABILITY,
                        )

                    h.record_case(
                        pmp_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "describe_summary": describe_summary,
                            "mysql_prepare_diff": my_prep_diff,
                            "steps": pmp_steps,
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
                    # Business Case 2: Reverse Interleaved M -> P -> M + rebind
                    # ---------------------------------------------------------
                    mpm_cid = f"abs_values_M_P_M_{mode_label}"
                    mpm_steps: list[dict[str, Any]] = []
                    for step_idx, val in enumerate(REBIND_SEQUENCE):
                        m1 = _eval_mysql_abs_single(h, mysql_m, my_stmt_id, val, f"{mpm_cid}.s{step_idx}.m1")
                        p_i4_cat = _eval_pg_abs_single(
                            h, pg_conn, ABS_PG_INT4_SPEC, "pg_catalog_cast", val, stmt_names["int4:pg_catalog_cast"],
                            f"{mpm_cid}.s{step_idx}.i4_cat",
                        )
                        p_i4_unq = _eval_pg_abs_single(
                            h, pg_conn, ABS_PG_INT4_SPEC, "unqualified", val, stmt_names["int4:unqualified"],
                            f"{mpm_cid}.s{step_idx}.i4_unq",
                        )
                        p_i8_cat = _eval_pg_abs_single(
                            h, pg_conn, ABS_PG_INT8_SPEC, "pg_catalog_cast", val, stmt_names["int8:pg_catalog_cast"],
                            f"{mpm_cid}.s{step_idx}.i8_cat",
                        )
                        p_i8_unq = _eval_pg_abs_single(
                            h, pg_conn, ABS_PG_INT8_SPEC, "unqualified", val, stmt_names["int8:unqualified"],
                            f"{mpm_cid}.s{step_idx}.i8_unq",
                        )
                        m2 = _eval_mysql_abs_single(h, mysql_m, my_stmt_id, val, f"{mpm_cid}.s{step_idx}.m2")
                        h.check(
                            m1["ordinary_column"] == m2["ordinary_column"]
                            and m1["prepared_column"] == m2["prepared_column"],
                            f"{mpm_cid} MySQL metadata drifted across PG interleave",
                        )
                        ref_my_v = my_ref["values"][str(val)] if my_ref is not None else None
                        four_diff = abs_compare_four_endpoints(
                            h,
                            label=f"{mpm_cid}.s{step_idx}.m_p_m",
                            pg_local_field=p_i8_cat["exec_params_binary_field"],
                            pg_ref_field=(
                                pg_ref["values"]["int8:pg_catalog_cast"][str(val)]["exec_params_binary_field"]
                                if pg_ref is not None
                                else None
                            ),
                            mysql_local_col=m2["ordinary_column"],
                            mysql_ref_col=ref_my_v["ordinary_column"] if ref_my_v is not None else None,
                            mysql_local_warnings=m2["ordinary_warnings"],
                            mysql_ref_warnings=ref_my_v["ordinary_warnings"] if ref_my_v is not None else 0,
                            pg_local_value=p_i8_cat["expected_binary_hex"],
                            pg_ref_value=(
                                pg_ref["values"]["int8:pg_catalog_cast"][str(val)]["expected_binary_hex"]
                                if pg_ref is not None
                                else None
                            ),
                            mysql_local_value=m2["expected"],
                            mysql_ref_value=ref_my_v["expected"] if ref_my_v is not None else None,
                        )
                        mpm_steps.append(
                            {
                                "step": step_idx,
                                "val": val,
                                "m1": m1,
                                "pg_int4_pg_catalog": p_i4_cat,
                                "pg_int4_unqualified": p_i4_unq,
                                "pg_int8_pg_catalog": p_i8_cat,
                                "pg_int8_unqualified": p_i8_unq,
                                "m2": m2,
                                "four_endpoint_diff": four_diff,
                            }
                        )
                        h.record_stage(
                            mpm_cid,
                            f"step_{step_idx}_val_{val}",
                            "dual",
                            {"val": val, "four_endpoint_diff": four_diff},
                            capability=CAPABILITY,
                        )

                    h.record_case(
                        mpm_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "steps": mpm_steps,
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
                    # Business Case 3: NULL, zero-row (WHERE 1=0), and error descriptions
                    # ---------------------------------------------------------
                    nze_cid = f"abs_values_null_zero_error_desc_{mode_label}"
                    pg_nze = _eval_pg_null_zero_error(h, pg_conn, f"{nze_cid}.pg")
                    my_nze = _eval_mysql_null_zero_error(h, mysql_m, my_stmt_id, f"{nze_cid}.mysql")
                    ref_pg_nze = pg_ref["null_zero_error"] if pg_ref is not None else None
                    ref_my_nze = my_ref["null_zero_error"] if my_ref is not None else None
                    nze_diffs = {
                        "null_int4_pg_catalog_bin": abs_compare_four_endpoints(
                            h,
                            label=f"{nze_cid}.null_int4_cat_bin",
                            pg_local_field=pg_nze["null"]["int4:pg_catalog_cast"]["param_binary_field"],
                            pg_ref_field=(
                                ref_pg_nze["null"]["int4:pg_catalog_cast"]["param_binary_field"]
                                if ref_pg_nze is not None
                                else None
                            ),
                            mysql_local_col=my_nze["null"]["prepared_column"],
                            mysql_ref_col=(
                                ref_my_nze["null"]["prepared_column"] if ref_my_nze is not None else None
                            ),
                            mysql_local_warnings=my_nze["null"]["prepared_warnings"],
                            mysql_ref_warnings=(
                                ref_my_nze["null"]["prepared_warnings"] if ref_my_nze is not None else 0
                            ),
                            mysql_local_show_warnings=my_nze["null"]["prepared_show_warnings"],
                            allow_tidb_plan_cache_skip_warning=True,
                            pg_local_value=pg_nze["null"]["int4:pg_catalog_cast"]["rows_text"],
                            pg_ref_value=(
                                ref_pg_nze["null"]["int4:pg_catalog_cast"]["rows_text"]
                                if ref_pg_nze is not None
                                else None
                            ),
                            mysql_local_value=my_nze["null"]["rows"],
                            mysql_ref_value=ref_my_nze["null"]["rows"] if ref_my_nze is not None else None,
                        ),
                        "zero_row_int8_pg_catalog_bin": abs_compare_four_endpoints(
                            h,
                            label=f"{nze_cid}.zero_int8_cat_bin",
                            pg_local_field=pg_nze["zero_row"]["int8:pg_catalog_cast"]["param_binary_field"],
                            pg_ref_field=(
                                ref_pg_nze["zero_row"]["int8:pg_catalog_cast"]["param_binary_field"]
                                if ref_pg_nze is not None
                                else None
                            ),
                            mysql_local_col=my_nze["zero_row"]["prepared_execute_column"],
                            mysql_ref_col=(
                                ref_my_nze["zero_row"]["prepared_execute_column"]
                                if ref_my_nze is not None
                                else None
                            ),
                            mysql_local_warnings=my_nze["zero_row"]["prepared_warnings"],
                            mysql_ref_warnings=(
                                ref_my_nze["zero_row"]["prepared_warnings"] if ref_my_nze is not None else 0
                            ),
                            mysql_local_show_warnings=my_nze["zero_row"]["prepared_show_warnings"],
                            allow_tidb_plan_cache_skip_warning=True,
                            pg_local_value=0,
                            pg_ref_value=0 if ref_pg_nze is not None else None,
                            mysql_local_value=0,
                            mysql_ref_value=0 if ref_my_nze is not None else None,
                        ),
                    }
                    if ref_pg_nze is not None:
                        h.check(
                            pg_nze["error"]["arity_zero"]["sqlstate"]
                            == ref_pg_nze["error"]["arity_zero"]["sqlstate"],
                            f"{nze_cid} PG arity error sqlstate ref diff",
                        )
                    if ref_my_nze is not None:
                        h.check(
                            my_nze["error"]["arity_zero"]["error_code"]
                            == ref_my_nze["error"]["arity_zero"]["error_code"]
                            and my_nze["error"]["arity_zero"]["sqlstate"]
                            == ref_my_nze["error"]["arity_zero"]["sqlstate"],
                            f"{nze_cid} MySQL arity error ref diff",
                        )
                    h.record_stage(
                        nze_cid,
                        "null_zero_error_diff",
                        "dual",
                        {"diffs": nze_diffs},
                        capability=CAPABILITY,
                    )
                    h.record_case(
                        nze_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "pg": pg_nze,
                            "mysql": my_nze,
                            "four_endpoint_diffs": nze_diffs,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(nze_cid)
                finally:
                    for sname in stmt_names.values():
                        try:
                            h.pg_exec_ok(pg_conn, f"DEALLOCATE {sname}")
                        except Exception as err:
                            h.cleanup_errors.append(f"pg deallocate {sname}: {err}")
                    h.close_pg(pg_conn)

            # Raw PG wire v3.0 & v3.2 ParameterDescription + RowDescription probe (not business count)
            for ver, lbl in ((PROTOCOL_VERSION_30, "wire_3.0"), (PROTOCOL_VERSION_32, "wire_3.2")):
                wire_res = _run_raw_pg_wire_abs(h, ver, lbl, pg_ref)
                h.record_case(
                    f"abs_values_raw_pg_{lbl}",
                    wire_res,
                    category="probe",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=pg_ref is not None,
                    exact_reference_replayed=pg_ref_exact,
                    cleanup_verified=True,
                )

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
                "session state drifted during ABS execution",
            )
            indep_clean = _verify_independent_clean_state(h)
            h.mark_cleanup_verified(business_case_ids)
            h.record_case(
                "abs_values_final_clean_state",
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
                "task_id": "pg20_13_abs_values",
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
