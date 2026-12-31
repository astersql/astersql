# Copyright 2026 AsterSQL.
"""Task 14: ABS SQL NULL propagation and zero-row (WHERE 1=0) description across PG & MySQL.

Verifies `FUNC-ID-ABS` NULL propagation, zero-row (`WHERE 1=0`) metadata preservation,
and same-statement `NULL -> -42 -> NULL` rebinding across PostgreSQL and MySQL on the same
AsterSQL Server:
- PG `int4` (OID 23, size 4, typmod -1, table 0, attribute 0) and `int8` (OID 20, size 8,
  typmod -1, table 0, attribute 0) in BOTH unqualified (`abs(...)`) and schema-qualified
  ISO CAST (`pg_catalog.abs(CAST(... AS integer|bigint))`) forms across Simple,
  `PQexecParams`, `PQprepare`/`PQdescribePrepared`/`PQexecPrepared` (text `format=0` and
  binary `format=1`), and RawPgWire (`3.0`/`3.2`) verifying raw DataRow length `-1`
  (`b"\\x00\\x01\\xff\\xff\\xff\\xff"`) vs empty string and zero `DataRow` frames for `WHERE 1=0`.
- MySQL `COM_QUERY` and `COM_STMT_PREPARE`/`COM_STMT_EXECUTE` (`ABS(CAST(... AS SIGNED))`),
  verifying `type_code == 8` (`MYSQL_TYPE_LONGLONG`), signed (`(flags & MYSQL_UNSIGNED_FLAG) == 0`),
  `charset == 63`, `decimals == 0`, raw text NULL marker (`0xFB`) vs empty string (`0x00`),
  raw binary NULL bitmap (`0x00 0x04`) vs non-NULL `-42` (`0x00 0x00` + `<q` 42) and rebind
  back to `NULL`, plus zero row packets under `WHERE 1=0`.
- Interleaved `P -> M -> P` and reverse `M -> P -> M` orders across libpq `default`/`3.0`/`3.2`.
- Error description (zero fields/columns/rows) and immediate cross-entry recovery.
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
    PGRES_COMMAND_OK,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
    MysqlWireClient,
    abs_assert_mysql_column,
    abs_assert_pg_error_no_result,
    abs_assert_pg_field,
    abs_assert_mysql_error_no_result,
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

CAPABILITY = "FUNC-ID-ABS.null_propagation_and_zero_row_description"
REBIND_SEQUENCE: tuple[int | None, ...] = (None, -42, None)
ZERO_BIND_SEQUENCE: tuple[int | None, ...] = (None, -42, -1)
PG_SPECS: tuple[dict[str, Any], ...] = (ABS_PG_INT4_SPEC, ABS_PG_INT8_SPEC)
PG_STYLES: tuple[str, ...] = ("unqualified", "pg_catalog_cast")

# Wire-level PG DataRow encodings for 1-column NULL (len=-1) vs empty string (len=0)
PG_WIRE_NULL_DATAROW = struct.pack("!Hi", 1, -1)  # b"\x00\x01\xff\xff\xff\xff"
PG_WIRE_EMPTY_STR_DATAROW = struct.pack("!Hi", 1, 0)  # b"\x00\x01\x00\x00\x00\x00"

# Wire-level MySQL row packet encodings for 1-column NULL vs empty string / non-NULL 42
MYSQL_TEXT_NULL_ROW = b"\xfb"
MYSQL_TEXT_EMPTY_STR_ROW = b"\x00"
MYSQL_TEXT_42_ROW = b"\x0242"
MYSQL_BIN_NULL_ROW = b"\x00\x04"  # header 0x00, null_bitmap bit(0+2)=0x04, no payload
MYSQL_BIN_42_ROW = b"\x00\x00" + struct.pack("<q", 42)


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


def _assert_pg_null_row(h: CoexistHarness, obs: dict[str, Any], fmt: int, ctx: str) -> None:
    """Assert PG result is exactly 1 row of SQL NULL (distinct from '' and from 0 rows)."""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{ctx} status: {obs}")
    h.check(len(obs["fields"]) == 1, f"{ctx} nfields: {obs}")
    h.check(len(obs["rows"]) == 1, f"{ctx} expected 1 row (not 0 rows): {obs}")
    h.check(obs["rows"] == [[None]], f"{ctx} raw rows must be [[None]]: {obs}")
    if fmt == 0:
        h.check(obs["rows_text"] == [[None]], f"{ctx} text rows must be [[None]]: {obs}")
        h.check(obs["rows_text"] != [[""]], f"{ctx} NULL confused with empty string: {obs}")
    h.check(obs["rows"] != [[]], f"{ctx} row shape invalid: {obs}")


def _assert_pg_zero_rows(h: CoexistHarness, obs: dict[str, Any], ctx: str) -> None:
    """Assert PG WHERE 1=0 result has 0 rows while preserving the 1-column description."""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{ctx} status: {obs}")
    h.check(len(obs["fields"]) == 1, f"{ctx} zero-row must keep 1 field description: {obs}")
    h.check(obs["rows"] == [] and obs["rows_text"] == [], f"{ctx} expected 0 rows: {obs}")


def _eval_pg_null_zero_rebind(
    h: CoexistHarness,
    pg_conn: Any,
    spec: dict[str, Any],
    style: str,
    stmt_val: str,
    stmt_zero: str,
    desc_val_field: dict[str, Any],
    desc_zero_field: dict[str, Any],
    context_prefix: str,
) -> dict[str, Any]:
    """Evaluate PG ABS NULL, WHERE 1=0 zero-row, and NULL -> -42 -> NULL rebind for one signature."""
    tname = spec["type_name"]
    oid = spec["oid"]
    exp_42_t = abs_pg_expected_cell(tname, -42, 0)
    exp_42_b = abs_pg_expected_cell(tname, -42, 1)

    # 1. Ordinary Simple queries: literal NULL, literal -42 control, literal WHERE 1=0 (-42, -1, NULL)
    s_null = h.pg_exec_ok(pg_conn, _pg_literal_sql(style, spec, None))
    _assert_pg_null_row(h, s_null, 0, f"{context_prefix}.simple_null")
    f_s_null = abs_assert_pg_field(h, s_null["fields"][0], tname, expected_format=0, context=f"{context_prefix}.simple_null")

    s_42 = h.pg_exec_ok(pg_conn, _pg_literal_sql(style, spec, -42))
    h.check(s_42["status"] == PGRES_TUPLES_OK and s_42["rows_text"] == [[exp_42_t]], f"{context_prefix}.simple_42: {s_42}")
    f_s_42 = abs_assert_pg_field(h, s_42["fields"][0], tname, expected_format=0, context=f"{context_prefix}.simple_42")

    s_zero_fields: dict[str, dict[str, Any]] = {}
    for z_val in (None, -42, -1):
        z_label = "null" if z_val is None else str(z_val)
        obs_z = h.pg_exec_ok(pg_conn, _pg_literal_sql(style, spec, z_val, zero_row=True))
        _assert_pg_zero_rows(h, obs_z, f"{context_prefix}.simple_zero_{z_label}")
        s_zero_fields[z_label] = abs_assert_pg_field(
            h, obs_z["fields"][0], tname, expected_format=0, context=f"{context_prefix}.simple_zero_{z_label}"
        )

    # Verify ordinary NULL, non-NULL 42, zero-row, and prepared describe fields all match identically
    h.check(
        f_s_null == f_s_42 == s_zero_fields["null"] == s_zero_fields["-42"] == s_zero_fields["-1"] == desc_val_field == desc_zero_field,
        f"{context_prefix} PG Simple/Describe field drift: "
        f"null={f_s_null}, v42={f_s_42}, zero={s_zero_fields}, desc_v={desc_val_field}, desc_z={desc_zero_field}",
    )

    # 2. Extended PQexecParams (text=0 and binary=1): NULL, -42 control, WHERE 1=0 (NULL and -42)
    param_sql = _pg_param_sql(style, spec)
    zero_sql = _pg_param_sql(style, spec, zero_row=True)
    exec_params_fields: dict[str, dict[str, Any]] = {}
    for fmt, fmt_lbl in ((0, "text"), (1, "binary")):
        ep_null = h.pg_exec_params(
            pg_conn,
            param_sql,
            param_types=[oid],
            param_values=[None],
            param_formats=[fmt],
            result_format=fmt,
        )
        _assert_pg_null_row(h, ep_null, fmt, f"{context_prefix}.exec_params_null_{fmt_lbl}")
        f_ep_n = abs_assert_pg_field(
            h, ep_null["fields"][0], tname, expected_format=fmt, context=f"{context_prefix}.exec_params_null_{fmt_lbl}"
        )

        ep_42 = h.pg_exec_params(
            pg_conn,
            param_sql,
            param_types=[oid],
            param_values=[abs_pg_encode_param(tname, -42, fmt)],
            param_formats=[fmt],
            result_format=fmt,
        )
        exp_cell = exp_42_t if fmt == 0 else exp_42_b
        actual_rows = ep_42["rows_text"] if fmt == 0 else ep_42["rows"]
        h.check(
            ep_42["status"] == PGRES_TUPLES_OK and actual_rows == [[exp_cell]],
            f"{context_prefix}.exec_params_42_{fmt_lbl}: {ep_42}",
        )
        f_ep_42 = abs_assert_pg_field(
            h, ep_42["fields"][0], tname, expected_format=fmt, context=f"{context_prefix}.exec_params_42_{fmt_lbl}"
        )

        ep_z_null = h.pg_exec_params(
            pg_conn,
            zero_sql,
            param_types=[oid],
            param_values=[None],
            param_formats=[fmt],
            result_format=fmt,
        )
        _assert_pg_zero_rows(h, ep_z_null, f"{context_prefix}.exec_params_zero_null_{fmt_lbl}")
        f_ep_zn = abs_assert_pg_field(
            h, ep_z_null["fields"][0], tname, expected_format=fmt, context=f"{context_prefix}.exec_params_zero_null_{fmt_lbl}"
        )

        ep_z_42 = h.pg_exec_params(
            pg_conn,
            zero_sql,
            param_types=[oid],
            param_values=[abs_pg_encode_param(tname, -42, fmt)],
            param_formats=[fmt],
            result_format=fmt,
        )
        _assert_pg_zero_rows(h, ep_z_42, f"{context_prefix}.exec_params_zero_42_{fmt_lbl}")
        f_ep_z42 = abs_assert_pg_field(
            h, ep_z_42["fields"][0], tname, expected_format=fmt, context=f"{context_prefix}.exec_params_zero_42_{fmt_lbl}"
        )

        h.check(
            f_ep_n == f_ep_42 == f_ep_zn == f_ep_z42,
            f"{context_prefix} PQexecParams {fmt_lbl} field drift: {f_ep_n}, {f_ep_42}, {f_ep_zn}, {f_ep_z42}",
        )
        exec_params_fields[fmt_lbl] = {
            "null": f_ep_n,
            "val_42": f_ep_42,
            "zero_null": f_ep_zn,
            "zero_42": f_ep_z42,
        }

    # 3. Same prepared statement rebind sequence: NULL -> -42 -> NULL (in both text and binary)
    rebind_records: dict[str, list[dict[str, Any]]] = {}
    zero_prepared_fields: dict[str, dict[str, Any]] = {}
    for fmt, fmt_lbl in ((0, "text"), (1, "binary")):
        seq_out: list[dict[str, Any]] = []
        for idx, bval in enumerate(REBIND_SEQUENCE):
            encoded = abs_pg_encode_param(tname, bval, fmt)
            obs_p = h.pg_exec_prepared(
                pg_conn,
                stmt_val,
                param_values=[encoded],
                param_formats=[fmt],
                result_format=fmt,
            )
            f_p = abs_assert_pg_field(
                h, obs_p["fields"][0], tname, expected_format=fmt, context=f"{context_prefix}.prep_{fmt_lbl}_s{idx}"
            )
            if bval is None:
                _assert_pg_null_row(h, obs_p, fmt, f"{context_prefix}.prep_{fmt_lbl}_s{idx}_null")
                observed_cell: str | None = None
            else:
                exp_cell = abs_pg_expected_cell(tname, bval, fmt)
                got_rows = obs_p["rows_text"] if fmt == 0 else obs_p["rows"]
                h.check(
                    obs_p["status"] == PGRES_TUPLES_OK and got_rows == [[exp_cell]],
                    f"{context_prefix}.prep_{fmt_lbl}_s{idx}_val={bval}: {obs_p}",
                )
                observed_cell = got_rows[0][0]
            h.check(
                f_p == exec_params_fields[fmt_lbl]["null"],
                f"{context_prefix}.prep_{fmt_lbl}_s{idx} field mismatch vs exec_params: {f_p}",
            )
            seq_out.append({"step": idx, "input": bval, "cell": observed_cell, "field": f_p})
        rebind_records[fmt_lbl] = seq_out

        # Zero-row prepared statement bindings: NULL, -42, -1
        zp_fields: dict[str, dict[str, Any]] = {}
        for zval in ZERO_BIND_SEQUENCE:
            zlbl = "null" if zval is None else str(zval)
            obs_zp = h.pg_exec_prepared(
                pg_conn,
                stmt_zero,
                param_values=[abs_pg_encode_param(tname, zval, fmt)],
                param_formats=[fmt],
                result_format=fmt,
            )
            _assert_pg_zero_rows(h, obs_zp, f"{context_prefix}.prep_zero_{fmt_lbl}_{zlbl}")
            f_zp = abs_assert_pg_field(
                h, obs_zp["fields"][0], tname, expected_format=fmt, context=f"{context_prefix}.prep_zero_{fmt_lbl}_{zlbl}"
            )
            h.check(
                f_zp == exec_params_fields[fmt_lbl]["null"],
                f"{context_prefix}.prep_zero_{fmt_lbl}_{zlbl} field mismatch: {f_zp}",
            )
            zp_fields[zlbl] = f_zp
        zero_prepared_fields[fmt_lbl] = zp_fields

    h.check(h.pg_tx_status(pg_conn) == "I", f"{context_prefix} PG tx_status after eval")
    return {
        "type": tname,
        "style": style,
        "simple_null_field": f_s_null,
        "simple_42_field": f_s_42,
        "simple_42_value": exp_42_t,
        "simple_zero_field": s_zero_fields["null"],
        "describe_val_field": desc_val_field,
        "describe_zero_field": desc_zero_field,
        "exec_params_fields": exec_params_fields,
        "rebind": rebind_records,
        "zero_prepared_fields": zero_prepared_fields,
    }


def _eval_mysql_null_zero_rebind(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    stmt_val_id: int,
    stmt_val_desc: dict[str, Any],
    stmt_zero_id: int,
    stmt_zero_desc: dict[str, Any],
    context_prefix: str,
    *,
    is_local_tidb: bool = True,
) -> dict[str, Any]:
    """Evaluate MySQL ABS NULL, WHERE 1=0 zero-row, and NULL -> -42 -> NULL rebind."""
    # 1. Ordinary COM_QUERY: NULL, -42 control, WHERE 1=0 (-1, -42, NULL)
    ord_null = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(NULL AS SIGNED)) AS v")
    h.check(
        len(ord_null["rows"]) == 1 and ord_null["rows"] == [[None]] and ord_null["rows"] != [[""]],
        f"{context_prefix}.ord_null rows: {ord_null}",
    )
    h.check(len(ord_null["columns"]) == 1, f"{context_prefix}.ord_null ncols: {ord_null}")
    ord_null_w = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_ord_null = abs_assert_mysql_column(
        h,
        ord_null["columns"][0],
        warnings=ord_null["warnings"],
        show_warnings_rows=ord_null_w,
        context=f"{context_prefix}.ord_null",
    )

    ord_42 = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(-42 AS SIGNED)) AS v")
    h.check(ord_42["rows"] == [["42"]] and len(ord_42["columns"]) == 1, f"{context_prefix}.ord_42: {ord_42}")
    ord_42_w = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_ord_42 = abs_assert_mysql_column(
        h,
        ord_42["columns"][0],
        warnings=ord_42["warnings"],
        show_warnings_rows=ord_42_w,
        context=f"{context_prefix}.ord_42",
    )

    ord_zero_cols: dict[str, dict[str, Any]] = {}
    for zlbl, zexpr in (("null", "NULL"), ("-42", "-42"), ("-1", "-1")):
        res_z = h.mysql_ok(mysql_conn, f"SELECT ABS(CAST({zexpr} AS SIGNED)) AS v WHERE 1=0")
        h.check(res_z["rows"] == [] and len(res_z["columns"]) == 1, f"{context_prefix}.ord_zero_{zlbl}: {res_z}")
        w_z = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        ord_zero_cols[zlbl] = abs_assert_mysql_column(
            h,
            res_z["columns"][0],
            warnings=res_z["warnings"],
            show_warnings_rows=w_z,
            context=f"{context_prefix}.ord_zero_{zlbl}",
        )

    # Core column metadata must stay identical across NULL, non-NULL 42, zero-row, and prepare describe
    for core_k in ("catalog", "schema", "table", "org_table", "name", "org_name", "type_code", "charset", "decimals", "unsigned"):
        h.check(
            c_ord_null[core_k]
            == c_ord_42[core_k]
            == ord_zero_cols["null"][core_k]
            == ord_zero_cols["-42"][core_k]
            == ord_zero_cols["-1"][core_k]
            == stmt_val_desc[core_k]
            == stmt_zero_desc[core_k],
            f"{context_prefix} MySQL column '{core_k}' drifted across ordinary/zero/prepare",
        )

    # 2. Same prepared statement rebind: NULL -> -42 -> NULL
    rebind_out: list[dict[str, Any]] = []
    for idx, bval in enumerate(REBIND_SEQUENCE):
        ex = mysql_conn.stmt_execute(stmt_val_id, [(MYSQL_TYPE_LONGLONG, bval)])
        h.check(ex["ok"] and len(ex["columns"]) == 1, f"{context_prefix}.prep_s{idx}: {ex}")
        if bval is None:
            h.check(
                len(ex["rows"]) == 1 and ex["rows"] == [[None]] and ex["rows"] != [[""]],
                f"{context_prefix}.prep_s{idx} NULL expected [[None]]: {ex}",
            )
        else:
            h.check(ex["rows"] == [[str(abs(bval))]], f"{context_prefix}.prep_s{idx} val={bval}: {ex}")
        ex_w = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        c_ex = abs_assert_mysql_column(
            h,
            ex["columns"][0],
            warnings=ex["warnings"],
            show_warnings_rows=ex_w,
            allow_tidb_plan_cache_skip_warning=is_local_tidb,
            context=f"{context_prefix}.prep_s{idx}",
        )
        rebind_out.append(
            {
                "step": idx,
                "input": bval,
                "rows": ex["rows"],
                "column": c_ex,
                "warnings": ex["warnings"],
                "show_warnings": ex_w,
                "status_flags": ex["status_flags"],
            }
        )

    # Verify prepared execution columns stay identical across NULL -> -42 -> NULL rebinds
    h.check(
        rebind_out[0]["column"] == rebind_out[1]["column"] == rebind_out[2]["column"],
        f"{context_prefix} MySQL prepared execute column drifted across rebind: {rebind_out}",
    )

    # 3. Prepared zero-row WHERE 1=0 bindings: NULL, -42, -1
    zero_exec_out: dict[str, dict[str, Any]] = {}
    for zval in ZERO_BIND_SEQUENCE:
        zlbl = "null" if zval is None else str(zval)
        ex_z = mysql_conn.stmt_execute(stmt_zero_id, [(MYSQL_TYPE_LONGLONG, zval)])
        h.check(ex_z["ok"] and ex_z["rows"] == [] and len(ex_z["columns"]) == 1, f"{context_prefix}.prep_zero_{zlbl}: {ex_z}")
        ex_zw = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        c_ex_z = abs_assert_mysql_column(
            h,
            ex_z["columns"][0],
            warnings=ex_z["warnings"],
            show_warnings_rows=ex_zw,
            allow_tidb_plan_cache_skip_warning=is_local_tidb,
            context=f"{context_prefix}.prep_zero_{zlbl}",
        )
        h.check(
            c_ex_z == rebind_out[0]["column"],
            f"{context_prefix}.prep_zero_{zlbl} column drifted vs non-zero prepared execute: {c_ex_z} vs {rebind_out[0]['column']}",
        )
        zero_exec_out[zlbl] = {
            "rows": [],
            "column": c_ex_z,
            "warnings": ex_z["warnings"],
            "show_warnings": ex_zw,
            "status_flags": ex_z["status_flags"],
        }

    return {
        "ordinary_null_column": c_ord_null,
        "ordinary_null_warnings": ord_null["warnings"],
        "ordinary_42_column": c_ord_42,
        "ordinary_42_warnings": ord_42["warnings"],
        "ordinary_42_rows": ord_42["rows"],
        "ordinary_zero_column": ord_zero_cols["null"],
        "ordinary_zero_columns": ord_zero_cols,
        "prepare_val_column": stmt_val_desc,
        "prepare_zero_column": stmt_zero_desc,
        "rebind": rebind_out,
        "zero_prepared": zero_exec_out,
    }


def _read_mysql_raw_result_packets(client: MysqlWireClient, cmd_payload: bytes) -> tuple[list[dict[str, Any]], list[bytes]]:
    """Send a raw MySQL COM_QUERY or COM_STMT_EXECUTE packet and return (columns, raw_row_packets)."""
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


def _build_mysql_stmt_exec_payload(stmt_id: int, val: int | None) -> bytes:
    """Build a raw 1-param COM_STMT_EXECUTE packet for MYSQL_TYPE_LONGLONG (NULL or signed int64)."""
    payload = bytearray()
    payload.append(0x17)  # COM_STMT_EXECUTE
    payload.extend(struct.pack("<IBI", int(stmt_id), 0, 1))
    if val is None:
        payload.append(0x01)  # param 0 is NULL in null_bitmap
        payload.append(0x01)  # new_params_bound_flag
        payload.extend(struct.pack("<BB", MYSQL_TYPE_LONGLONG, 0))
    else:
        payload.append(0x00)  # param 0 non-NULL
        payload.append(0x01)  # new_params_bound_flag
        payload.extend(struct.pack("<BB", MYSQL_TYPE_LONGLONG, 0))
        payload.extend(struct.pack("<q", int(val)))
    return bytes(payload)


def _probe_mysql_wire_null_bitmap(
    h: CoexistHarness,
    client: MysqlWireClient,
    context_prefix: str,
) -> dict[str, Any]:
    """Verify exact MySQL wire bytes: text 0xFB NULL vs empty string, binary 0x00 0x04 NULL bitmap, and 0 rows."""
    # 1. Text protocol raw row packets
    c_tn, rows_tn = _read_mysql_raw_result_packets(
        client, b"\x03" + b"SELECT ABS(CAST(NULL AS SIGNED)) AS v"
    )
    h.check(len(rows_tn) == 1 and rows_tn[0] == MYSQL_TEXT_NULL_ROW, f"{context_prefix} text NULL raw pkt: {rows_tn!r}")
    h.check(rows_tn[0] != MYSQL_TEXT_EMPTY_STR_ROW, f"{context_prefix} text NULL must differ from empty string")
    col_tn = abs_assert_mysql_column(h, c_tn[0], context=f"{context_prefix}.wire_text_null")

    c_t42, rows_t42 = _read_mysql_raw_result_packets(
        client, b"\x03" + b"SELECT ABS(CAST(-42 AS SIGNED)) AS v"
    )
    h.check(len(rows_t42) == 1 and rows_t42[0] == MYSQL_TEXT_42_ROW, f"{context_prefix} text -42 raw pkt: {rows_t42!r}")
    col_t42 = abs_assert_mysql_column(h, c_t42[0], context=f"{context_prefix}.wire_text_42")

    c_tz, rows_tz = _read_mysql_raw_result_packets(
        client, b"\x03" + b"SELECT ABS(CAST(NULL AS SIGNED)) AS v WHERE 1=0"
    )
    h.check(rows_tz == [], f"{context_prefix} text WHERE 1=0 must emit 0 row packets: {rows_tz!r}")
    col_tz = abs_assert_mysql_column(h, c_tz[0], context=f"{context_prefix}.wire_text_zero")

    # 2. Binary protocol raw row packets (NULL bitmap 0x04 -> -42 -> NULL bitmap 0x04 + WHERE 1=0)
    prep_v = client.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v")
    h.check(prep_v["ok"] and prep_v["num_columns"] == 1, f"{context_prefix} wire prep_v: {prep_v}")
    prep_z = client.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v WHERE 1=0")
    h.check(prep_z["ok"] and prep_z["num_columns"] == 1, f"{context_prefix} wire prep_z: {prep_z}")
    try:
        c_bn1, rows_bn1 = _read_mysql_raw_result_packets(
            client, _build_mysql_stmt_exec_payload(prep_v["stmt_id"], None)
        )
        h.check(
            len(rows_bn1) == 1 and rows_bn1[0] == MYSQL_BIN_NULL_ROW,
            f"{context_prefix} binary NULL raw pkt expected 0004: {rows_bn1!r}",
        )
        col_bn1 = abs_assert_mysql_column(h, c_bn1[0], context=f"{context_prefix}.wire_bin_null_1")

        c_b42, rows_b42 = _read_mysql_raw_result_packets(
            client, _build_mysql_stmt_exec_payload(prep_v["stmt_id"], -42)
        )
        h.check(
            len(rows_b42) == 1 and rows_b42[0] == MYSQL_BIN_42_ROW,
            f"{context_prefix} binary -42 raw pkt expected 0000+42(i64le): {rows_b42!r}",
        )
        col_b42 = abs_assert_mysql_column(h, c_b42[0], context=f"{context_prefix}.wire_bin_42")

        c_bn2, rows_bn2 = _read_mysql_raw_result_packets(
            client, _build_mysql_stmt_exec_payload(prep_v["stmt_id"], None)
        )
        h.check(
            len(rows_bn2) == 1 and rows_bn2[0] == MYSQL_BIN_NULL_ROW,
            f"{context_prefix} binary NULL rebind raw pkt expected 0004 (no stale 42): {rows_bn2!r}",
        )
        col_bn2 = abs_assert_mysql_column(h, c_bn2[0], context=f"{context_prefix}.wire_bin_null_2")

        c_bz_n, rows_bz_n = _read_mysql_raw_result_packets(
            client, _build_mysql_stmt_exec_payload(prep_z["stmt_id"], None)
        )
        h.check(rows_bz_n == [], f"{context_prefix} binary WHERE 1=0 NULL must emit 0 row packets: {rows_bz_n!r}")
        col_bz_n = abs_assert_mysql_column(h, c_bz_n[0], context=f"{context_prefix}.wire_bin_zero_null")

        c_bz_42, rows_bz_42 = _read_mysql_raw_result_packets(
            client, _build_mysql_stmt_exec_payload(prep_z["stmt_id"], -42)
        )
        h.check(rows_bz_42 == [], f"{context_prefix} binary WHERE 1=0 -42 must emit 0 row packets: {rows_bz_42!r}")
        col_bz_42 = abs_assert_mysql_column(h, c_bz_42[0], context=f"{context_prefix}.wire_bin_zero_42")

        return {
            "text_null_hex": rows_tn[0].hex(),
            "text_42_hex": rows_t42[0].hex(),
            "text_zero_row_count": len(rows_tz),
            "bin_null_1_hex": rows_bn1[0].hex(),
            "bin_42_hex": rows_b42[0].hex(),
            "bin_null_2_hex": rows_bn2[0].hex(),
            "bin_zero_null_row_count": len(rows_bz_n),
            "bin_zero_42_row_count": len(rows_bz_42),
            "columns": {
                "text_null": col_tn,
                "text_42": col_t42,
                "text_zero": col_tz,
                "bin_null_1": col_bn1,
                "bin_42": col_b42,
                "bin_null_2": col_bn2,
                "bin_zero_null": col_bz_n,
                "bin_zero_42": col_bz_42,
            },
        }
    finally:
        client.stmt_close(prep_v["stmt_id"])
        client.stmt_close(prep_z["stmt_id"])


def _eval_pg_errors_and_recovery(
    h: CoexistHarness, pg_conn: Any, context_prefix: str
) -> dict[str, Any]:
    """Verify PG ABS error cases emit no description/rows and recover immediately for NULL/42/zero-row."""
    err_arity = h.pg_exec(pg_conn, "SELECT abs() AS v")
    e1 = abs_assert_pg_error_no_result(
        h,
        err_arity,
        "42883",
        actual_tx_status=h.pg_tx_status(pg_conn),
        expected_tx_status="I",
        context=f"{context_prefix}.pg_arity0",
    )
    err_bad_null = h.pg_exec(pg_conn, "SELECT abs(NULL::text) AS v")
    e2 = abs_assert_pg_error_no_result(
        h,
        err_bad_null,
        "42883",
        actual_tx_status=h.pg_tx_status(pg_conn),
        expected_tx_status="I",
        context=f"{context_prefix}.pg_null_text",
    )

    # Immediate recovery on the same connection: NULL, -42, zero-row
    rec_null = h.pg_exec_ok(pg_conn, "SELECT pg_catalog.abs(CAST(NULL AS integer)) AS v")
    _assert_pg_null_row(h, rec_null, 0, f"{context_prefix}.pg_rec_null")
    f_rec_null = abs_assert_pg_field(h, rec_null["fields"][0], "int4", expected_format=0, context=f"{context_prefix}.pg_rec_null")

    rec_42 = h.pg_exec_ok(pg_conn, "SELECT pg_catalog.abs(CAST((-42) AS bigint)) AS v")
    h.check(rec_42["rows_text"] == [["42"]], f"{context_prefix}.pg_rec_42: {rec_42}")
    f_rec_42 = abs_assert_pg_field(h, rec_42["fields"][0], "int8", expected_format=0, context=f"{context_prefix}.pg_rec_42")

    rec_zero = h.pg_exec_ok(pg_conn, "SELECT pg_catalog.abs(CAST(NULL AS bigint)) AS v WHERE 1=0")
    _assert_pg_zero_rows(h, rec_zero, f"{context_prefix}.pg_rec_zero")
    f_rec_zero = abs_assert_pg_field(h, rec_zero["fields"][0], "int8", expected_format=0, context=f"{context_prefix}.pg_rec_zero")

    return {
        "arity_zero": e1,
        "null_text_type_error": e2,
        "recovery_null_field": f_rec_null,
        "recovery_42_field": f_rec_42,
        "recovery_zero_field": f_rec_zero,
    }


def _eval_mysql_errors_and_recovery(
    h: CoexistHarness, mysql_conn: MysqlWireClient, context_prefix: str
) -> dict[str, Any]:
    """Verify MySQL ABS error emits no columns/rows and recovers immediately for NULL/42/zero-row."""
    err_res = mysql_conn.query("SELECT ABS() AS v")
    e1 = abs_assert_mysql_error_no_result(
        h, err_res, 1582, "42000", context=f"{context_prefix}.mysql_arity0"
    )

    rec_null = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(NULL AS SIGNED)) AS v")
    h.check(rec_null["rows"] == [[None]], f"{context_prefix}.mysql_rec_null: {rec_null}")
    w_n = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_rec_null = abs_assert_mysql_column(
        h, rec_null["columns"][0], warnings=rec_null["warnings"], show_warnings_rows=w_n, context=f"{context_prefix}.mysql_rec_null"
    )

    rec_42 = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(-42 AS SIGNED)) AS v")
    h.check(rec_42["rows"] == [["42"]], f"{context_prefix}.mysql_rec_42: {rec_42}")
    w_42 = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_rec_42 = abs_assert_mysql_column(
        h, rec_42["columns"][0], warnings=rec_42["warnings"], show_warnings_rows=w_42, context=f"{context_prefix}.mysql_rec_42"
    )

    rec_zero = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(NULL AS SIGNED)) AS v WHERE 1=0")
    h.check(rec_zero["rows"] == [] and len(rec_zero["columns"]) == 1, f"{context_prefix}.mysql_rec_zero: {rec_zero}")
    w_z = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_rec_zero = abs_assert_mysql_column(
        h, rec_zero["columns"][0], warnings=rec_zero["warnings"], show_warnings_rows=w_z, context=f"{context_prefix}.mysql_rec_zero"
    )

    return {
        "arity_zero": e1,
        "recovery_null_column": c_rec_null,
        "recovery_42_column": c_rec_42,
        "recovery_zero_column": c_rec_zero,
    }


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay the full PG NULL, zero-row, rebind, and error matrix on PG18_REFERENCE_DSN."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    ref_data: dict[str, Any] = {"signatures": {}, "errors": {}}
    stmts_to_dealloc: list[str] = []
    try:
        for spec in PG_SPECS:
            tname = spec["type_name"]
            oid = spec["oid"]
            for style in PG_STYLES:
                key = f"{tname}:{style}"
                sv = f"ref_abs_n_{tname}_{style}"
                sz = f"ref_abs_z_{tname}_{style}"
                pv = h.pg_prepare(pg_ref, sv, _pg_param_sql(style, spec), [oid])
                h.check(pv["status"] == PGRES_COMMAND_OK, f"PG ref prepare {sv}: {pv}")
                stmts_to_dealloc.append(sv)
                dv = h.pg_describe_prepared(pg_ref, sv)
                h.check(dv["status"] == PGRES_COMMAND_OK and len(dv["fields"]) == 1, f"PG ref describe {sv}: {dv}")
                dv_field = abs_assert_pg_field(h, dv["fields"][0], tname, expected_format=0, context=f"pg_ref.desc.{sv}")

                pz = h.pg_prepare(pg_ref, sz, _pg_param_sql(style, spec, zero_row=True), [oid])
                h.check(pz["status"] == PGRES_COMMAND_OK, f"PG ref prepare {sz}: {pz}")
                stmts_to_dealloc.append(sz)
                dz = h.pg_describe_prepared(pg_ref, sz)
                h.check(dz["status"] == PGRES_COMMAND_OK and len(dz["fields"]) == 1, f"PG ref describe {sz}: {dz}")
                dz_field = abs_assert_pg_field(h, dz["fields"][0], tname, expected_format=0, context=f"pg_ref.desc.{sz}")

                ref_data["signatures"][key] = _eval_pg_null_zero_rebind(
                    h, pg_ref, spec, style, sv, sz, dv_field, dz_field, f"pg_ref.{key}"
                )

        ref_data["errors"] = _eval_pg_errors_and_recovery(h, pg_ref, "pg_ref.err")
        exact_pg = h.mark_pg_reference_replayed("abs_null_pg_reference_replay")
        h.record_stage(
            "abs_null_reference",
            "pg_reference_replay",
            "pg",
            {
                "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
                "exact_target_180006": exact_pg,
                "signatures": list(ref_data["signatures"].keys()),
                "errors": ref_data["errors"],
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
    """Replay the full MySQL NULL, zero-row, rebind, wire bitmap, and error matrix on MYSQL8_REFERENCE."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None

    sv_id: int | None = None
    sz_id: int | None = None
    try:
        pv = my_ref.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v")
        h.check(pv["ok"] and pv["num_params"] == 1 and pv["num_columns"] == 1, f"MySQL ref prep_v: {pv}")
        sv_id = pv["stmt_id"]
        c_pv = abs_assert_mysql_column(h, pv["column_defs"][0], context="mysql_ref.prep_v")

        pz = my_ref.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v WHERE 1=0")
        h.check(pz["ok"] and pz["num_params"] == 1 and pz["num_columns"] == 1, f"MySQL ref prep_z: {pz}")
        sz_id = pz["stmt_id"]
        c_pz = abs_assert_mysql_column(h, pz["column_defs"][0], context="mysql_ref.prep_z")

        eval_res = _eval_mysql_null_zero_rebind(
            h, my_ref, sv_id, c_pv, sz_id, c_pz, "mysql_ref", is_local_tidb=False
        )
        err_res = _eval_mysql_errors_and_recovery(h, my_ref, "mysql_ref.err")
        wire_res = _probe_mysql_wire_null_bitmap(h, my_ref, "mysql_ref.wire")

        h.mark_mysql_reference_replayed("abs_null_mysql_reference_replay")
        ref_data = {
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "eval": eval_res,
            "errors": err_res,
            "wire": wire_res,
        }
        h.record_stage(
            "abs_null_reference",
            "mysql_reference_replay",
            "mysql",
            {
                "version": ref_data["version"],
                "prepare_val_column": c_pv,
                "prepare_zero_column": c_pz,
                "wire_null_hex": {
                    "text_null_hex": wire_res["text_null_hex"],
                    "bin_null_1_hex": wire_res["bin_null_1_hex"],
                    "bin_42_hex": wire_res["bin_42_hex"],
                    "bin_null_2_hex": wire_res["bin_null_2_hex"],
                },
                "errors": err_res,
            },
            capability=CAPABILITY,
        )
        return ref_data
    finally:
        if sv_id is not None:
            try:
                my_ref.stmt_close(sv_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref close sv: {err}")
        if sz_id is not None:
            try:
                my_ref.stmt_close(sz_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref close sz: {err}")
        h.close_mysql(my_ref)


def _run_raw_pg_wire_null_zero(
    h: CoexistHarness,
    version: int,
    label: str,
    pg_ref: dict[str, Any] | None,
) -> dict[str, Any]:
    """Verify exact RawPgWire DataRow -1 length (NULL), -42 rebind, NULL rebind, and 0-DataRow WHERE 1=0."""
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    checked: list[dict[str, Any]] = []
    try:
        for spec in PG_SPECS:
            tname = spec["type_name"]
            oid = spec["oid"]
            size = spec["size"]
            pack_fmt = spec["pack_fmt"]
            for style in PG_STYLES:
                key = f"{tname}:{style}"
                sql_val = _pg_param_sql(style, spec)
                wire.send_msg(b"P", build_parse("s_val", sql_val, [oid]))
                wire.send_msg(b"D", build_describe("S", "s_val"))
                wire.send_msg(b"S", b"")
                dm = wire.read_until_ready()
                h.check(not any(t == b"E" for t, _ in dm), f"{label} {key} stmt desc err: {dm}")
                pdesc = parse_param_desc(next(b for t, b in dm if t == b"t"))
                h.check(pdesc == [oid], f"{label} {key} param_desc: {pdesc}")
                stmt_field = abs_assert_pg_field(
                    h,
                    parse_row_desc(next(b for t, b in dm if t == b"T"))[0],
                    tname,
                    expected_format=0,
                    context=f"{label}.{key}.stmt_desc",
                )
                ref_sig = pg_ref["signatures"][key] if pg_ref is not None else None
                stmt_diff = abs_compare_pg_field_with_ref(
                    h,
                    stmt_field,
                    ref_sig["describe_val_field"] if ref_sig is not None else None,
                    label=f"{label}.{key}.stmt_desc",
                )

                rebind_wire_hex: dict[str, list[str]] = {}
                for fmt, fmt_lbl in ((0, "text"), (1, "binary")):
                    hexes: list[str] = []
                    for step_idx, bval in enumerate(REBIND_SEQUENCE):
                        raw_param = abs_pg_encode_param(tname, bval, fmt)
                        wire.send_msg(b"B", build_bind("", "s_val", [fmt], [raw_param], [fmt]))
                        wire.send_msg(b"D", build_describe("P", ""))
                        wire.send_msg(b"E", build_execute("", 0))
                        wire.send_msg(b"S", b"")
                        msgs = wire.read_until_ready()
                        h.check(not any(t == b"E" for t, _ in msgs), f"{label} {key} {fmt_lbl} s{step_idx} err: {msgs}")
                        p_field = abs_assert_pg_field(
                            h,
                            parse_row_desc(next(b for t, b in msgs if t == b"T"))[0],
                            tname,
                            expected_format=fmt,
                            context=f"{label}.{key}.{fmt_lbl}.s{step_idx}",
                        )
                        raw_d_bodies = [b for t, b in msgs if t == b"D"]
                        h.check(len(raw_d_bodies) == 1, f"{label} {key} {fmt_lbl} s{step_idx} expected 1 DataRow: {msgs}")
                        d_body = raw_d_bodies[0]
                        hexes.append(d_body.hex())
                        parsed_row = parse_data_row(d_body)
                        if bval is None:
                            h.check(
                                d_body == PG_WIRE_NULL_DATAROW,
                                f"{label} {key} {fmt_lbl} s{step_idx} DataRow must have -1 len ({PG_WIRE_NULL_DATAROW.hex()}), got {d_body.hex()}",
                            )
                            h.check(
                                d_body != PG_WIRE_EMPTY_STR_DATAROW,
                                f"{label} {key} {fmt_lbl} s{step_idx} NULL confused with empty string DataRow",
                            )
                            h.check(parsed_row == [None], f"{label} {key} parsed NULL: {parsed_row}")
                        else:
                            if fmt == 0:
                                val_bytes = b"42"
                                exp_body = struct.pack("!Hi", 1, len(val_bytes)) + val_bytes
                            else:
                                val_bytes = struct.pack(pack_fmt, 42)
                                exp_body = struct.pack("!Hi", 1, size) + val_bytes
                            h.check(
                                d_body == exp_body and parsed_row == [val_bytes],
                                f"{label} {key} {fmt_lbl} s{step_idx} -42 DataRow mismatch: got {d_body.hex()} exp {exp_body.hex()}",
                            )
                        cmd_tag = next(b for t, b in msgs if t == b"C")
                        h.check(cmd_tag == b"SELECT 1\x00", f"{label} {key} cmd_tag: {cmd_tag!r}")
                        if step_idx == 0 and ref_sig is not None:
                            abs_compare_pg_field_with_ref(
                                h,
                                p_field,
                                ref_sig["rebind"][fmt_lbl][0]["field"],
                                label=f"{label}.{key}.{fmt_lbl}.portal",
                            )
                    rebind_wire_hex[fmt_lbl] = hexes

                # WHERE 1=0 on RawPgWire: Statement + Portal RowDescription preserved, ZERO DataRow frames
                sql_zero = _pg_param_sql(style, spec, zero_row=True)
                wire.send_msg(b"P", build_parse("s_zero", sql_zero, [oid]))
                wire.send_msg(b"D", build_describe("S", "s_zero"))
                wire.send_msg(b"S", b"")
                zdm = wire.read_until_ready()
                h.check(not any(t == b"E" for t, _ in zdm), f"{label} {key} zero stmt desc err: {zdm}")
                z_stmt_field = abs_assert_pg_field(
                    h,
                    parse_row_desc(next(b for t, b in zdm if t == b"T"))[0],
                    tname,
                    expected_format=0,
                    context=f"{label}.{key}.zero_stmt_desc",
                )
                h.check(z_stmt_field == stmt_field, f"{label} {key} zero stmt desc drifted from non-zero")

                for fmt in (0, 1):
                    for zval in (None, -42):
                        wire.send_msg(
                            b"B",
                            build_bind("", "s_zero", [fmt], [abs_pg_encode_param(tname, zval, fmt)], [fmt]),
                        )
                        wire.send_msg(b"D", build_describe("P", ""))
                        wire.send_msg(b"E", build_execute("", 0))
                        wire.send_msg(b"S", b"")
                        zm = wire.read_until_ready()
                        h.check(not any(t == b"E" for t, _ in zm), f"{label} {key} zero exec err: {zm}")
                        abs_assert_pg_field(
                            h,
                            parse_row_desc(next(b for t, b in zm if t == b"T"))[0],
                            tname,
                            expected_format=fmt,
                            context=f"{label}.{key}.zero_portal_f{fmt}",
                        )
                        h.check(not any(t == b"D" for t, _ in zm), f"{label} {key} zero must emit 0 DataRow frames")
                        z_tag = next(b for t, b in zm if t == b"C")
                        h.check(z_tag == b"SELECT 0\x00", f"{label} {key} zero cmd_tag: {z_tag!r}")

                wire.send_msg(b"C", build_close("S", "s_val"))
                wire.send_msg(b"C", build_close("S", "s_zero"))
                wire.send_msg(b"S", b"")
                cm = wire.read_until_ready()
                h.check(not any(t == b"E" for t, _ in cm), f"{label} {key} close err: {cm}")

                checked.append(
                    {
                        "key": key,
                        "param_oids": pdesc,
                        "stmt_row_desc": stmt_field,
                        "zero_stmt_row_desc": z_stmt_field,
                        "stmt_ref_diff": stmt_diff,
                        "rebind_datarow_hex": rebind_wire_hex,
                    }
                )

        # Wire-level error framing (no T/D frames) followed by immediate NULL recovery
        wire.send_msg(b"Q", b"SELECT abs() AS v\x00")
        em = wire.read_until_ready()
        h.check([t for t, _ in em] == [b"E", b"Z"], f"{label} error tags: {em}")
        ef = parse_error_fields(em[0][1])
        h.check(ef.get("C") == "42883" and em[1] == (b"Z", b"I"), f"{label} err fields: {ef}")

        wire.send_msg(b"Q", b"SELECT abs(NULL::int4) AS v\x00")
        rm = wire.read_until_ready()
        h.check([t for t, _ in rm] == [b"T", b"D", b"C", b"Z"], f"{label} recovery tags: {rm}")
        h.check(rm[1][1] == PG_WIRE_NULL_DATAROW, f"{label} recovery NULL DataRow: {rm[1][1].hex()}")
        return {
            "wire_version": label,
            "checked": checked,
            "error_sqlstate": ef.get("C", ""),
            "recovery_null_datarow_hex": rm[1][1].hex(),
        }
    finally:
        h.close_pg_wire(wire)


def _compare_four_for_signature(
    h: CoexistHarness,
    label: str,
    pg_local: dict[str, Any],
    pg_ref_sig: dict[str, Any] | None,
    my_local: dict[str, Any],
    my_ref_eval: dict[str, Any] | None,
) -> dict[str, Any]:
    """Run 4-endpoint comparison across ordinary NULL, prepared binary rebind, and prepared zero-row."""
    return {
        "ordinary_null": abs_compare_four_endpoints(
            h,
            label=f"{label}.ordinary_null",
            pg_local_field=pg_local["simple_null_field"],
            pg_ref_field=pg_ref_sig["simple_null_field"] if pg_ref_sig is not None else None,
            mysql_local_col=my_local["ordinary_null_column"],
            mysql_ref_col=my_ref_eval["ordinary_null_column"] if my_ref_eval is not None else None,
            mysql_local_warnings=my_local["ordinary_null_warnings"],
            mysql_ref_warnings=my_ref_eval["ordinary_null_warnings"] if my_ref_eval is not None else 0,
            pg_local_value=[[None]],
            pg_ref_value=[[None]] if pg_ref_sig is not None else None,
            mysql_local_value=[[None]],
            mysql_ref_value=[[None]] if my_ref_eval is not None else None,
        ),
        "prepared_rebind_null_to_42_to_null": abs_compare_four_endpoints(
            h,
            label=f"{label}.prep_rebind_bin",
            pg_local_field=pg_local["rebind"]["binary"][2]["field"],
            pg_ref_field=pg_ref_sig["rebind"]["binary"][2]["field"] if pg_ref_sig is not None else None,
            mysql_local_col=my_local["rebind"][2]["column"],
            mysql_ref_col=my_ref_eval["rebind"][2]["column"] if my_ref_eval is not None else None,
            mysql_local_warnings=my_local["rebind"][2]["warnings"],
            mysql_ref_warnings=my_ref_eval["rebind"][2]["warnings"] if my_ref_eval is not None else 0,
            mysql_local_show_warnings=my_local["rebind"][2]["show_warnings"],
            allow_tidb_plan_cache_skip_warning=True,
            pg_local_value=[r["cell"] for r in pg_local["rebind"]["binary"]],
            pg_ref_value=[r["cell"] for r in pg_ref_sig["rebind"]["binary"]] if pg_ref_sig is not None else None,
            mysql_local_value=[r["rows"] for r in my_local["rebind"]],
            mysql_ref_value=[r["rows"] for r in my_ref_eval["rebind"]] if my_ref_eval is not None else None,
        ),
        "prepared_zero_row": abs_compare_four_endpoints(
            h,
            label=f"{label}.prep_zero_bin",
            pg_local_field=pg_local["zero_prepared_fields"]["binary"]["null"],
            pg_ref_field=pg_ref_sig["zero_prepared_fields"]["binary"]["null"] if pg_ref_sig is not None else None,
            mysql_local_col=my_local["zero_prepared"]["null"]["column"],
            mysql_ref_col=my_ref_eval["zero_prepared"]["null"]["column"] if my_ref_eval is not None else None,
            mysql_local_warnings=my_local["zero_prepared"]["null"]["warnings"],
            mysql_ref_warnings=my_ref_eval["zero_prepared"]["null"]["warnings"] if my_ref_eval is not None else 0,
            mysql_local_show_warnings=my_local["zero_prepared"]["null"]["show_warnings"],
            allow_tidb_plan_cache_skip_warning=True,
            pg_local_value=0,
            pg_ref_value=0 if pg_ref_sig is not None else None,
            mysql_local_value=0,
            mysql_ref_value=0 if my_ref_eval is not None else None,
        ),
    }


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_14_abs_null", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        mysql_m = h.open_mysql(database=db_d)
        pg_init = h.open_pg(dbname=db_d)
        h.configure_rc_isolation(pg_init, mysql_m)

        before_snap = _capture_snapshot_and_mapping(h, pg_init, mysql_m)
        h.record_case(
            "abs_null_identity_and_initial_snapshot",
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

        # Replay reference endpoints (if configured) before local business cases
        pg_ref, pg_ref_exact = _replay_pg_reference(h)
        my_ref = _replay_mysql_reference(h)
        both_refs_replayed = pg_ref is not None and my_ref is not None
        both_refs_exact = pg_ref_exact and my_ref is not None
        my_ref_eval = my_ref["eval"] if my_ref is not None else None

        # Prepare local MySQL statements once and verify COM_STMT_PREPARE column descriptions
        prep_mv = mysql_m.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v")
        h.check(
            prep_mv["ok"] and prep_mv["num_params"] == 1 and prep_mv["num_columns"] == 1,
            f"local MySQL prepare val: {prep_mv}",
        )
        my_val_id = prep_mv["stmt_id"]
        my_val_desc = abs_assert_mysql_column(h, prep_mv["column_defs"][0], context="local.mysql.prep_val")

        prep_mz = mysql_m.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v WHERE 1=0")
        h.check(
            prep_mz["ok"] and prep_mz["num_params"] == 1 and prep_mz["num_columns"] == 1,
            f"local MySQL prepare zero: {prep_mz}",
        )
        my_zero_id = prep_mz["stmt_id"]
        my_zero_desc = abs_assert_mysql_column(h, prep_mz["column_defs"][0], context="local.mysql.prep_zero")
        h.check(my_val_desc == my_zero_desc, f"local MySQL prepare val vs zero desc drift: {my_val_desc} vs {my_zero_desc}")

        my_prep_val_diff = abs_compare_mysql_column_with_ref(
            h,
            my_val_desc,
            my_ref_eval["prepare_val_column"] if my_ref_eval is not None else None,
            label="local.mysql.prep_val_desc",
        )
        my_prep_zero_diff = abs_compare_mysql_column_with_ref(
            h,
            my_zero_desc,
            my_ref_eval["prepare_zero_column"] if my_ref_eval is not None else None,
            label="local.mysql.prep_zero_desc",
        )
        h.record_stage(
            "abs_null_mysql_prepare",
            "prepare_describe",
            "mysql",
            {
                "val_column_def": my_val_desc,
                "zero_column_def": my_zero_desc,
                "val_ref_diff": my_prep_val_diff,
                "zero_ref_diff": my_prep_zero_diff,
            },
            capability=CAPABILITY,
        )

        business_case_ids: list[str] = []
        try:
            for mode_label, extra_params in h.protocol_modes():
                pg_conn = h.open_pg(dbname=db_d, extra_params=extra_params)
                stmt_val_names: dict[str, str] = {}
                stmt_zero_names: dict[str, str] = {}
                desc_val_fields: dict[str, dict[str, Any]] = {}
                desc_zero_fields: dict[str, dict[str, Any]] = {}
                describe_diffs: dict[str, Any] = {}
                try:
                    # Prepare & Describe all 4 PG signatures (val & zero-row)
                    for spec in PG_SPECS:
                        tname = spec["type_name"]
                        oid = spec["oid"]
                        for style in PG_STYLES:
                            key = f"{tname}:{style}"
                            sv = f"abs_n_{tname}_{style}"
                            sz = f"abs_z_{tname}_{style}"
                            pv = h.pg_prepare(pg_conn, sv, _pg_param_sql(style, spec), [oid])
                            h.check(pv["status"] == PGRES_COMMAND_OK, f"{mode_label} prepare {sv}: {pv}")
                            stmt_val_names[key] = sv
                            dv = h.pg_describe_prepared(pg_conn, sv)
                            h.check(dv["status"] == PGRES_COMMAND_OK and len(dv["fields"]) == 1, f"{mode_label} desc {sv}: {dv}")
                            dv_f = abs_assert_pg_field(h, dv["fields"][0], tname, expected_format=0, context=f"{mode_label}.desc.{sv}")
                            desc_val_fields[key] = dv_f

                            pz = h.pg_prepare(pg_conn, sz, _pg_param_sql(style, spec, zero_row=True), [oid])
                            h.check(pz["status"] == PGRES_COMMAND_OK, f"{mode_label} prepare {sz}: {pz}")
                            stmt_zero_names[key] = sz
                            dz = h.pg_describe_prepared(pg_conn, sz)
                            h.check(dz["status"] == PGRES_COMMAND_OK and len(dz["fields"]) == 1, f"{mode_label} desc {sz}: {dz}")
                            dz_f = abs_assert_pg_field(h, dz["fields"][0], tname, expected_format=0, context=f"{mode_label}.desc.{sz}")
                            desc_zero_fields[key] = dz_f

                            h.check(dv_f == dz_f, f"{mode_label} {key} describe val vs zero mismatch: {dv_f} vs {dz_f}")
                            ref_sig = pg_ref["signatures"][key] if pg_ref is not None else None
                            describe_diffs[key] = {
                                "val": abs_compare_pg_field_with_ref(
                                    h, dv_f, ref_sig["describe_val_field"] if ref_sig is not None else None, label=f"{mode_label}.desc_val.{key}"
                                ),
                                "zero": abs_compare_pg_field_with_ref(
                                    h, dz_f, ref_sig["describe_zero_field"] if ref_sig is not None else None, label=f"{mode_label}.desc_zero.{key}"
                                ),
                            }

                    # ---------------------------------------------------------
                    # Business Case 1: Interleaved P -> M -> P (NULL, WHERE 1=0, rebind)
                    # ---------------------------------------------------------
                    pmp_cid = f"abs_null_zero_P_M_P_{mode_label}"
                    pg_i4_unq = _eval_pg_null_zero_rebind(
                        h, pg_conn, ABS_PG_INT4_SPEC, "unqualified",
                        stmt_val_names["int4:unqualified"], stmt_zero_names["int4:unqualified"],
                        desc_val_fields["int4:unqualified"], desc_zero_fields["int4:unqualified"],
                        f"{pmp_cid}.pg_i4_unq",
                    )
                    pg_i4_cat = _eval_pg_null_zero_rebind(
                        h, pg_conn, ABS_PG_INT4_SPEC, "pg_catalog_cast",
                        stmt_val_names["int4:pg_catalog_cast"], stmt_zero_names["int4:pg_catalog_cast"],
                        desc_val_fields["int4:pg_catalog_cast"], desc_zero_fields["int4:pg_catalog_cast"],
                        f"{pmp_cid}.pg_i4_cat",
                    )
                    my_mid = _eval_mysql_null_zero_rebind(
                        h, mysql_m, my_val_id, my_val_desc, my_zero_id, my_zero_desc,
                        f"{pmp_cid}.mysql", is_local_tidb=True,
                    )
                    pg_i8_unq = _eval_pg_null_zero_rebind(
                        h, pg_conn, ABS_PG_INT8_SPEC, "unqualified",
                        stmt_val_names["int8:unqualified"], stmt_zero_names["int8:unqualified"],
                        desc_val_fields["int8:unqualified"], desc_zero_fields["int8:unqualified"],
                        f"{pmp_cid}.pg_i8_unq",
                    )
                    pg_i8_cat = _eval_pg_null_zero_rebind(
                        h, pg_conn, ABS_PG_INT8_SPEC, "pg_catalog_cast",
                        stmt_val_names["int8:pg_catalog_cast"], stmt_zero_names["int8:pg_catalog_cast"],
                        desc_val_fields["int8:pg_catalog_cast"], desc_zero_fields["int8:pg_catalog_cast"],
                        f"{pmp_cid}.pg_i8_cat",
                    )

                    pmp_diffs = {
                        "int4_unqualified": _compare_four_for_signature(
                            h, f"{pmp_cid}.i4_unq", pg_i4_unq,
                            pg_ref["signatures"]["int4:unqualified"] if pg_ref is not None else None,
                            my_mid, my_ref_eval,
                        ),
                        "int4_pg_catalog_cast": _compare_four_for_signature(
                            h, f"{pmp_cid}.i4_cat", pg_i4_cat,
                            pg_ref["signatures"]["int4:pg_catalog_cast"] if pg_ref is not None else None,
                            my_mid, my_ref_eval,
                        ),
                        "int8_unqualified": _compare_four_for_signature(
                            h, f"{pmp_cid}.i8_unq", pg_i8_unq,
                            pg_ref["signatures"]["int8:unqualified"] if pg_ref is not None else None,
                            my_mid, my_ref_eval,
                        ),
                        "int8_pg_catalog_cast": _compare_four_for_signature(
                            h, f"{pmp_cid}.i8_cat", pg_i8_cat,
                            pg_ref["signatures"]["int8:pg_catalog_cast"] if pg_ref is not None else None,
                            my_mid, my_ref_eval,
                        ),
                    }
                    h.record_stage(
                        pmp_cid,
                        "four_endpoint_diff",
                        "dual",
                        {"describe_diffs": describe_diffs, "diffs": pmp_diffs},
                        capability=CAPABILITY,
                    )
                    h.record_case(
                        pmp_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "pg_int4_unqualified": pg_i4_unq,
                            "pg_int4_pg_catalog_cast": pg_i4_cat,
                            "mysql": my_mid,
                            "pg_int8_unqualified": pg_i8_unq,
                            "pg_int8_pg_catalog_cast": pg_i8_cat,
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
                    # Business Case 2: Reverse Interleaved M -> P -> M
                    # ---------------------------------------------------------
                    mpm_cid = f"abs_null_zero_M_P_M_{mode_label}"
                    my_before = _eval_mysql_null_zero_rebind(
                        h, mysql_m, my_val_id, my_val_desc, my_zero_id, my_zero_desc,
                        f"{mpm_cid}.m1", is_local_tidb=True,
                    )
                    pg_i8_rev = _eval_pg_null_zero_rebind(
                        h, pg_conn, ABS_PG_INT8_SPEC, "pg_catalog_cast",
                        stmt_val_names["int8:pg_catalog_cast"], stmt_zero_names["int8:pg_catalog_cast"],
                        desc_val_fields["int8:pg_catalog_cast"], desc_zero_fields["int8:pg_catalog_cast"],
                        f"{mpm_cid}.pg_i8_cat",
                    )
                    pg_i4_rev = _eval_pg_null_zero_rebind(
                        h, pg_conn, ABS_PG_INT4_SPEC, "pg_catalog_cast",
                        stmt_val_names["int4:pg_catalog_cast"], stmt_zero_names["int4:pg_catalog_cast"],
                        desc_val_fields["int4:pg_catalog_cast"], desc_zero_fields["int4:pg_catalog_cast"],
                        f"{mpm_cid}.pg_i4_cat",
                    )
                    my_after = _eval_mysql_null_zero_rebind(
                        h, mysql_m, my_val_id, my_val_desc, my_zero_id, my_zero_desc,
                        f"{mpm_cid}.m2", is_local_tidb=True,
                    )
                    h.check(
                        my_before["ordinary_null_column"] == my_after["ordinary_null_column"]
                        and my_before["ordinary_zero_column"] == my_after["ordinary_zero_column"]
                        and my_before["rebind"][0]["column"] == my_after["rebind"][0]["column"],
                        f"{mpm_cid} MySQL NULL/zero metadata drifted across PG interleave",
                    )
                    mpm_diff = _compare_four_for_signature(
                        h, f"{mpm_cid}.m_p_m", pg_i8_rev,
                        pg_ref["signatures"]["int8:pg_catalog_cast"] if pg_ref is not None else None,
                        my_after, my_ref_eval,
                    )
                    h.record_stage(
                        mpm_cid,
                        "reverse_interleave_diff",
                        "dual",
                        {"diff": mpm_diff},
                        capability=CAPABILITY,
                    )
                    h.record_case(
                        mpm_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "mysql_before": my_before,
                            "pg_int8_pg_catalog_cast": pg_i8_rev,
                            "pg_int4_pg_catalog_cast": pg_i4_rev,
                            "mysql_after": my_after,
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
                    # Business Case 3: Error description & cross-entry recovery
                    # ---------------------------------------------------------
                    err_cid = f"abs_null_zero_error_recovery_{mode_label}"
                    pg_err = _eval_pg_errors_and_recovery(h, pg_conn, f"{err_cid}.pg")
                    # Cross-entry MySQL stays completely healthy after PG errors
                    my_after_pg_err = h.mysql_ok(mysql_m, "SELECT ABS(CAST(NULL AS SIGNED)) AS v")
                    h.check(my_after_pg_err["rows"] == [[None]], f"{err_cid} MySQL after PG error: {my_after_pg_err}")
                    abs_assert_mysql_column(h, my_after_pg_err["columns"][0], warnings=my_after_pg_err["warnings"], context=f"{err_cid}.my_after_pg_err")

                    my_err = _eval_mysql_errors_and_recovery(h, mysql_m, f"{err_cid}.mysql")
                    # Cross-entry PG stays completely healthy after MySQL error
                    pg_after_my_err = h.pg_exec_ok(pg_conn, "SELECT abs(NULL::int4) AS v WHERE 1=0")
                    _assert_pg_zero_rows(h, pg_after_my_err, f"{err_cid}.pg_after_my_err")
                    abs_assert_pg_field(h, pg_after_my_err["fields"][0], "int4", expected_format=0, context=f"{err_cid}.pg_after_my_err")

                    if pg_ref is not None:
                        h.check(
                            pg_err["arity_zero"]["sqlstate"] == pg_ref["errors"]["arity_zero"]["sqlstate"]
                            and pg_err["null_text_type_error"]["sqlstate"] == pg_ref["errors"]["null_text_type_error"]["sqlstate"],
                            f"{err_cid} PG error SQLSTATE ref diff: {pg_err} vs {pg_ref['errors']}",
                        )
                    if my_ref is not None:
                        h.check(
                            my_err["arity_zero"]["error_code"] == my_ref["errors"]["arity_zero"]["error_code"]
                            and my_err["arity_zero"]["sqlstate"] == my_ref["errors"]["arity_zero"]["sqlstate"],
                            f"{err_cid} MySQL error ref diff: {my_err} vs {my_ref['errors']}",
                        )
                    err_recovery_diff = abs_compare_four_endpoints(
                        h,
                        label=f"{err_cid}.recovery_null",
                        pg_local_field=pg_err["recovery_null_field"],
                        pg_ref_field=pg_ref["errors"]["recovery_null_field"] if pg_ref is not None else None,
                        mysql_local_col=my_err["recovery_null_column"],
                        mysql_ref_col=my_ref["errors"]["recovery_null_column"] if my_ref is not None else None,
                        pg_local_value=[[None]],
                        pg_ref_value=[[None]] if pg_ref is not None else None,
                        mysql_local_value=[[None]],
                        mysql_ref_value=[[None]] if my_ref is not None else None,
                    )
                    h.record_stage(
                        err_cid,
                        "error_and_recovery_diff",
                        "dual",
                        {"recovery_diff": err_recovery_diff},
                        capability=CAPABILITY,
                    )
                    h.record_case(
                        err_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "pg": pg_err,
                            "mysql": my_err,
                            "recovery_diff": err_recovery_diff,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(err_cid)
                finally:
                    for sname in (*stmt_val_names.values(), *stmt_zero_names.values()):
                        try:
                            h.pg_exec_ok(pg_conn, f"DEALLOCATE {sname}")
                        except Exception as err:
                            h.cleanup_errors.append(f"pg deallocate {sname}: {err}")
                    h.close_pg(pg_conn)

            # Raw PG wire v3.0 & v3.2: exact DataRow -1 length vs empty string & 0-DataRow WHERE 1=0
            for ver, lbl in ((PROTOCOL_VERSION_30, "wire_3.0"), (PROTOCOL_VERSION_32, "wire_3.2")):
                wire_res = _run_raw_pg_wire_null_zero(h, ver, lbl, pg_ref)
                h.record_case(
                    f"abs_null_raw_pg_{lbl}",
                    wire_res,
                    category="probe",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=pg_ref is not None,
                    exact_reference_replayed=pg_ref_exact,
                    cleanup_verified=True,
                )

            # Raw MySQL wire probe: exact 0xFB text NULL & 0x00 0x04 binary NULL bitmap vs MySQL ref
            mysql_wire_conn = h.open_mysql(database=db_d)
            try:
                my_wire_local = _probe_mysql_wire_null_bitmap(h, mysql_wire_conn, "local.mysql.wire")
            finally:
                h.close_mysql(mysql_wire_conn)
            if my_ref is not None:
                for wire_key in (
                    "text_null_hex",
                    "text_42_hex",
                    "text_zero_row_count",
                    "bin_null_1_hex",
                    "bin_42_hex",
                    "bin_null_2_hex",
                    "bin_zero_null_row_count",
                    "bin_zero_42_row_count",
                ):
                    h.check(
                        my_wire_local[wire_key] == my_ref["wire"][wire_key],
                        f"MySQL wire {wire_key} mismatch vs ref: local={my_wire_local[wire_key]!r} ref={my_ref['wire'][wire_key]!r}",
                    )
            h.record_case(
                "abs_null_mysql_wire_bitmap",
                {
                    "local": my_wire_local,
                    "ref_wire_bytes": (
                        {
                            "text_null_hex": my_ref["wire"]["text_null_hex"],
                            "text_42_hex": my_ref["wire"]["text_42_hex"],
                            "bin_null_1_hex": my_ref["wire"]["bin_null_1_hex"],
                            "bin_42_hex": my_ref["wire"]["bin_42_hex"],
                            "bin_null_2_hex": my_ref["wire"]["bin_null_2_hex"],
                        }
                        if my_ref is not None
                        else None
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
                "session state drifted during ABS NULL/zero-row execution",
            )
            indep_clean = _verify_independent_clean_state(h)
            h.mark_cleanup_verified(business_case_ids)
            h.record_case(
                "abs_null_final_clean_state",
                {"after_snapshot": after_snap, "independent_observers": indep_clean},
                category="cleanup",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=True,
                cleanup_verified=True,
            )
        finally:
            try:
                mysql_m.stmt_close(my_val_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql close val stmt: {err}")
            try:
                mysql_m.stmt_close(my_zero_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql close zero stmt: {err}")

    print(
        json.dumps(
            {
                "task_id": "pg20_14_abs_null",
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
