# Copyright 2026 AsterSQL.
"""Task 16: ABS min int8/BIGINT overflow, error stages, tx recovery, and cross-entry isolation.

Verifies `FUNC-ID-ABS` minimum signed integer overflow and recovery on the same AsterSQL Server
across PostgreSQL and MySQL entries:
- PG `int8` minimum `-9223372036854775808` (and `int4` minimum `-2147483648` supplementary check)
  in BOTH unqualified (`abs(...)`) and schema-qualified ISO CAST (`pg_catalog.abs(CAST(... AS bigint))`)
  forms across Simple Q, `PQexecParams`, `PQprepare`/`PQdescribePrepared`/`PQexecPrepared`
  (text `format=0` and binary `format=1`), and RawPgWire (`3.0` / `3.2`).
- Pinpoints actual first error stage across `Parse`, `Describe`, `Bind`, and `Execute` for
  constant folding and parameterized inputs (`22003`, zero fields/rows, no `T`/`D` frames).
- Explicit transaction recovery on PG: `BEGIN` (`T`) -> overflow (`22003`) -> `E` -> standalone
  `Sync` preserves `E` -> subsequent statement rejected with `25P02` (`E`) -> MySQL `M` succeeds
  with `ABS(CAST(-7 AS SIGNED))` = `7` during PG `E` -> `ROLLBACK` returns to `I` -> PG recovers
  and rebinds same prepared statement with `-7` -> `7` (`OID 20, size 8, mod -1`).
- MySQL `SIGNED` minimum `-9223372036854775808` via `COM_QUERY` and `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`
  in both autocommit and explicit `BEGIN`/`ROLLBACK` (`error_code == 1690`, `sqlstate == "22003"`,
  zero columns/rows, `SHOW WARNINGS` capture); PG succeeds with `int4`/`int8` `-7 -> 7` during MySQL
  error; MySQL recovers and re-executes same prepared statement with `-7 -> 7` (`type_code == 8`,
  signed / no `MYSQL_UNSIGNED_FLAG`).
- Interleaved `P -> M -> P` and reverse `M -> P -> M` orders across libpq `default`/`3.0`/`3.2`,
  plus NULL and zero-row (`WHERE 1=0`) descriptions for PG `int4` (`23/4/-1`), PG `int8` (`20/8/-1`),
  and MySQL `SIGNED` (`type_code == 8`, no `UNSIGNED`).
- Full 4-endpoint (local PG, ref PG, local MySQL, ref MySQL) comparison using the shared ABS
  helpers in `pg20_coexist_common.py`, plus independent post-run cleanup verification.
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

CAPABILITY = "FUNC-ID-ABS.min_int_overflow_and_recovery"
INT4_MIN = -2147483648
INT4_MAX = 2147483647
INT8_MIN = -9223372036854775808
INT8_MAX = 9223372036854775807
RECOVERY_VAL = -7
PG_STYLES: tuple[str, ...] = ("unqualified", "pg_catalog_cast")
PG_SPECS: tuple[dict[str, Any], ...] = (ABS_PG_INT4_SPEC, ABS_PG_INT8_SPEC)

MYSQL_CONST_OVERFLOW_SQL = f"SELECT ABS(CAST({INT8_MIN} AS SIGNED)) AS v"
MYSQL_PARAM_SQL = "SELECT ABS(CAST(? AS SIGNED)) AS v"
MYSQL_VALID_NEG7_SQL = f"SELECT ABS(CAST({RECOVERY_VAL} AS SIGNED)) AS v"


def _pg_literal_sql(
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


def _assert_pg_valid_abs(
    h: CoexistHarness,
    obs: dict[str, Any],
    type_name: str,
    val: int | None,
    fmt: int,
    ctx: str,
) -> dict[str, Any]:
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{ctx} expected TUPLES_OK: {obs}")
    h.check(len(obs["fields"]) == 1, f"{ctx} expected 1 field: {obs}")
    field = abs_assert_pg_field(h, obs["fields"][0], type_name, expected_format=fmt, context=ctx)
    if val is None:
        h.check(obs["rows"] == [[None]], f"{ctx} expected [[None]]: {obs}")
        if fmt == 0:
            h.check(obs["rows_text"] == [[None]], f"{ctx} expected text [[None]]: {obs}")
    else:
        exp = abs_pg_expected_cell(type_name, val, fmt)
        actual_rows = obs["rows_text"] if fmt == 0 else obs["rows"]
        h.check(actual_rows == [[exp]], f"{ctx} expected [[{exp!r}]], got {actual_rows}")
    return field


def _mysql_peer_neg7_check(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    my_stmt_id: int,
    ctx: str,
    *,
    is_local_tidb: bool = True,
) -> dict[str, Any]:
    """Verify MySQL entry stays completely healthy during PG overflow / aborted tx E."""
    res_q = h.mysql_ok(mysql_conn, MYSQL_VALID_NEG7_SQL)
    h.check(res_q["rows"] == [["7"]] and len(res_q["columns"]) == 1, f"{ctx}.q: {res_q}")
    w_q = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    col_q = abs_assert_mysql_column(
        h, res_q["columns"][0], warnings=res_q["warnings"], show_warnings_rows=w_q, context=f"{ctx}.q"
    )

    res_p = mysql_conn.stmt_execute(my_stmt_id, [(MYSQL_TYPE_LONGLONG, RECOVERY_VAL)])
    h.check(res_p["ok"] and res_p["rows"] == [["7"]] and len(res_p["columns"]) == 1, f"{ctx}.stmt: {res_p}")
    w_p = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    col_p = abs_assert_mysql_column(
        h,
        res_p["columns"][0],
        warnings=res_p["warnings"],
        show_warnings_rows=w_p,
        allow_tidb_plan_cache_skip_warning=is_local_tidb,
        context=f"{ctx}.stmt",
    )
    return {
        "ordinary_rows": res_q["rows"],
        "ordinary_column": col_q,
        "ordinary_warnings": res_q["warnings"],
        "prepared_rows": res_p["rows"],
        "prepared_column": col_p,
        "prepared_warnings": res_p["warnings"],
        "prepared_show_warnings": w_p,
    }


def _pg_peer_neg7_check(
    h: CoexistHarness,
    pg_conn: Any,
    ctx: str,
) -> dict[str, Any]:
    """Verify PG entry stays completely healthy (int4 & int8) during MySQL overflow."""
    obs_i4 = h.pg_exec_ok(pg_conn, _pg_literal_sql("pg_catalog_cast", ABS_PG_INT4_SPEC, RECOVERY_VAL))
    f_i4 = _assert_pg_valid_abs(h, obs_i4, "int4", RECOVERY_VAL, 0, f"{ctx}.pg_int4")
    obs_i8 = h.pg_exec_ok(pg_conn, _pg_literal_sql("unqualified", ABS_PG_INT8_SPEC, RECOVERY_VAL))
    f_i8 = _assert_pg_valid_abs(h, obs_i8, "int8", RECOVERY_VAL, 0, f"{ctx}.pg_int8")
    h.check(h.pg_tx_status(pg_conn) == "I", f"{ctx} PG tx_status must remain I")
    return {
        "int4_rows": obs_i4["rows_text"],
        "int4_field": f_i4,
        "int8_rows": obs_i8["rows_text"],
        "int8_field": f_i8,
        "tx_status": h.pg_tx_status(pg_conn),
    }


def _eval_pg_const_and_param_overflow(
    h: CoexistHarness,
    pg_conn: Any,
    style: str,
    stmt_prefix: str,
    ctx: str,
    *,
    peer_mysql: tuple[MysqlWireClient, int] | None = None,
) -> dict[str, Any]:
    """Run PG int8 min overflow across constant-folding and param text/binary (autocommit & BEGIN)."""
    spec = ABS_PG_INT8_SPEC
    const_sql = _pg_literal_sql(style, spec, INT8_MIN)
    valid_sql = _pg_literal_sql(style, spec, RECOVERY_VAL)
    param_sql = _pg_param_sql(style, spec)
    out: dict[str, Any] = {"style": style, "const_sql": const_sql, "param_sql": param_sql}

    def _run_peer(tag: str) -> dict[str, Any] | None:
        if peer_mysql is None:
            return None
        return _mysql_peer_neg7_check(h, peer_mysql[0], peer_mysql[1], f"{ctx}.{tag}.mysql_peer")

    # 1. Constant folding — Simple Q autocommit
    err_q = h.pg_exec(pg_conn, const_sql)
    e_q = abs_assert_pg_error_no_result(
        h,
        err_q,
        "22003",
        actual_tx_status=h.pg_tx_status(pg_conn),
        expected_tx_status="I",
        context=f"{ctx}.const_simple_ac",
    )
    peer_q = _run_peer("const_simple_ac")
    rec_q = h.pg_exec_ok(pg_conn, valid_sql)
    f_rec_q = _assert_pg_valid_abs(h, rec_q, "int8", RECOVERY_VAL, 0, f"{ctx}.const_simple_ac.rec")
    out["const_simple_ac"] = {
        "first_error_stage": "simple_query",
        "error": e_q,
        "mysql_peer": peer_q,
        "recovery_field": f_rec_q,
        "recovery_rows": rec_q["rows_text"],
    }

    # 2. Constant folding — Extended PQprepare / PQdescribePrepared / PQexecPrepared autocommit
    cstmt = f"{stmt_prefix}_c_{style}"
    prep_c = h.pg_prepare(pg_conn, cstmt, const_sql)
    cstmt_prepared = False
    try:
        if prep_c["status"] == PGRES_FATAL_ERROR:
            e_c = abs_assert_pg_error_no_result(
                h,
                prep_c,
                "22003",
                actual_tx_status=h.pg_tx_status(pg_conn),
                expected_tx_status="I",
                context=f"{ctx}.const_ext_prepare",
            )
            c_stage = "prepare"
            c_desc_field = None
        else:
            h.check(prep_c["status"] == PGRES_COMMAND_OK, f"{ctx}.const_ext_prepare: {prep_c}")
            cstmt_prepared = True
            desc_c = h.pg_describe_prepared(pg_conn, cstmt)
            if desc_c["status"] == PGRES_FATAL_ERROR:
                e_c = abs_assert_pg_error_no_result(
                    h,
                    desc_c,
                    "22003",
                    actual_tx_status=h.pg_tx_status(pg_conn),
                    expected_tx_status="I",
                    context=f"{ctx}.const_ext_describe",
                )
                c_stage = "describe"
                c_desc_field = None
            else:
                h.check(desc_c["status"] == PGRES_COMMAND_OK and len(desc_c["fields"]) == 1, f"{ctx}.const_ext_desc: {desc_c}")
                c_desc_field = abs_assert_pg_field(
                    h, desc_c["fields"][0], "int8", expected_format=0, context=f"{ctx}.const_ext_desc"
                )
                ex_c = h.pg_exec_prepared(pg_conn, cstmt, [])
                e_c = abs_assert_pg_error_no_result(
                    h,
                    ex_c,
                    "22003",
                    actual_tx_status=h.pg_tx_status(pg_conn),
                    expected_tx_status="I",
                    context=f"{ctx}.const_ext_execute",
                )
                c_stage = "execute"
        peer_ce = _run_peer("const_ext_ac")
        rec_ce = h.pg_exec_ok(pg_conn, valid_sql)
        f_rec_ce = _assert_pg_valid_abs(h, rec_ce, "int8", RECOVERY_VAL, 0, f"{ctx}.const_ext_ac.rec")
        out["const_ext_ac"] = {
            "first_error_stage": c_stage,
            "describe_field": c_desc_field,
            "error": e_c,
            "mysql_peer": peer_ce,
            "recovery_field": f_rec_ce,
            "recovery_rows": rec_ce["rows_text"],
        }
    finally:
        if cstmt_prepared:
            h.pg_exec_ok(pg_conn, f"DEALLOCATE {cstmt}")

    # 3. Constant folding — Explicit BEGIN -> E -> peer MySQL ok -> 25P02 (still E) -> ROLLBACK -> I -> recover
    h.pg_exec_ok(pg_conn, "BEGIN")
    h.check(h.pg_tx_status(pg_conn) == "T", f"{ctx}.const_tx begin status")
    err_tx = h.pg_exec(pg_conn, const_sql)
    e_tx = abs_assert_pg_error_no_result(
        h,
        err_tx,
        "22003",
        actual_tx_status=h.pg_tx_status(pg_conn),
        expected_tx_status="E",
        context=f"{ctx}.const_tx_err",
    )
    peer_tx = _run_peer("const_tx_in_E")
    aborted_tx = h.pg_exec(pg_conn, valid_sql)
    e_aborted = abs_assert_pg_error_no_result(
        h,
        aborted_tx,
        "25P02",
        actual_tx_status=h.pg_tx_status(pg_conn),
        expected_tx_status="E",
        context=f"{ctx}.const_tx_25P02",
    )
    h.pg_exec_ok(pg_conn, "ROLLBACK")
    h.check(h.pg_tx_status(pg_conn) == "I", f"{ctx}.const_tx rollback status")
    rec_tx = h.pg_exec_ok(pg_conn, valid_sql)
    f_rec_tx = _assert_pg_valid_abs(h, rec_tx, "int8", RECOVERY_VAL, 0, f"{ctx}.const_tx.rec")
    out["const_explicit_tx"] = {
        "first_error_stage": "simple_query_in_tx",
        "error": e_tx,
        "aborted_followup": e_aborted,
        "mysql_peer_during_E": peer_tx,
        "tx_after_rollback": h.pg_tx_status(pg_conn),
        "recovery_field": f_rec_tx,
        "recovery_rows": rec_tx["rows_text"],
    }

    # 4. Parameterized overflow ($1::int8): Prepare + Describe + PQexecParams + PQexecPrepared (text & binary)
    pstmt = f"{stmt_prefix}_p_{style}"
    prep_p = h.pg_prepare(pg_conn, pstmt, param_sql, param_types=[OID_INT8])
    h.check(prep_p["status"] == PGRES_COMMAND_OK, f"{ctx}.param_prepare: {prep_p}")
    try:
        desc_p = h.pg_describe_prepared(pg_conn, pstmt)
        h.check(desc_p["status"] == PGRES_COMMAND_OK and len(desc_p["fields"]) == 1, f"{ctx}.param_desc: {desc_p}")
        desc_p_field = abs_assert_pg_field(
            h, desc_p["fields"][0], "int8", expected_format=0, context=f"{ctx}.param_desc"
        )
        out["param_describe_field"] = desc_p_field
        out["param_formats"] = {}

        for fmt_label, fmt in (("text", 0), ("binary", 1)):
            min_encoded = abs_pg_encode_param("int8", INT8_MIN, fmt)
            ok_encoded = abs_pg_encode_param("int8", RECOVERY_VAL, fmt)

            # 4a. PQexecParams autocommit
            ep_err = h.pg_exec_params(
                pg_conn,
                param_sql,
                param_types=[OID_INT8],
                param_values=[min_encoded],
                param_formats=[fmt],
                result_format=fmt,
            )
            e_ep = abs_assert_pg_error_no_result(
                h,
                ep_err,
                "22003",
                actual_tx_status=h.pg_tx_status(pg_conn),
                expected_tx_status="I",
                context=f"{ctx}.exec_params_{fmt_label}_ac",
            )
            peer_ep = _run_peer(f"exec_params_{fmt_label}_ac")
            ep_rec = h.pg_exec_params(
                pg_conn,
                param_sql,
                param_types=[OID_INT8],
                param_values=[ok_encoded],
                param_formats=[fmt],
                result_format=fmt,
            )
            f_ep_rec = _assert_pg_valid_abs(
                h, ep_rec, "int8", RECOVERY_VAL, fmt, f"{ctx}.exec_params_{fmt_label}_ac.rec"
            )

            # 4b. PQexecPrepared autocommit -> rebind same statement with -7
            ex_ac = h.pg_exec_prepared(
                pg_conn,
                pstmt,
                param_values=[min_encoded],
                param_formats=[fmt],
                result_format=fmt,
            )
            e_ex_ac = abs_assert_pg_error_no_result(
                h,
                ex_ac,
                "22003",
                actual_tx_status=h.pg_tx_status(pg_conn),
                expected_tx_status="I",
                context=f"{ctx}.exec_prep_{fmt_label}_ac",
            )
            peer_ex_ac = _run_peer(f"exec_prep_{fmt_label}_ac")
            rec_ac = h.pg_exec_prepared(
                pg_conn,
                pstmt,
                param_values=[ok_encoded],
                param_formats=[fmt],
                result_format=fmt,
            )
            f_rec_ac = _assert_pg_valid_abs(
                h, rec_ac, "int8", RECOVERY_VAL, fmt, f"{ctx}.exec_prep_{fmt_label}_ac.rec"
            )

            # 4c. PQexecPrepared explicit BEGIN -> E -> peer MySQL ok -> 25P02 -> ROLLBACK -> I -> rebind -7
            h.pg_exec_ok(pg_conn, "BEGIN")
            h.check(h.pg_tx_status(pg_conn) == "T", f"{ctx}.exec_prep_{fmt_label}_tx begin")
            ex_tx = h.pg_exec_prepared(
                pg_conn,
                pstmt,
                param_values=[min_encoded],
                param_formats=[fmt],
                result_format=fmt,
            )
            e_ex_tx = abs_assert_pg_error_no_result(
                h,
                ex_tx,
                "22003",
                actual_tx_status=h.pg_tx_status(pg_conn),
                expected_tx_status="E",
                context=f"{ctx}.exec_prep_{fmt_label}_tx",
            )
            peer_ex_tx = _run_peer(f"exec_prep_{fmt_label}_tx_in_E")
            ab_tx = h.pg_exec_prepared(
                pg_conn,
                pstmt,
                param_values=[ok_encoded],
                param_formats=[fmt],
                result_format=fmt,
            )
            e_ab_tx = abs_assert_pg_error_no_result(
                h,
                ab_tx,
                "25P02",
                actual_tx_status=h.pg_tx_status(pg_conn),
                expected_tx_status="E",
                context=f"{ctx}.exec_prep_{fmt_label}_tx_25P02",
            )
            h.pg_exec_ok(pg_conn, "ROLLBACK")
            h.check(h.pg_tx_status(pg_conn) == "I", f"{ctx}.exec_prep_{fmt_label}_tx rollback")
            rec_tx_p = h.pg_exec_prepared(
                pg_conn,
                pstmt,
                param_values=[ok_encoded],
                param_formats=[fmt],
                result_format=fmt,
            )
            f_rec_tx_p = _assert_pg_valid_abs(
                h, rec_tx_p, "int8", RECOVERY_VAL, fmt, f"{ctx}.exec_prep_{fmt_label}_tx.rec"
            )

            out["param_formats"][fmt_label] = {
                "format": fmt,
                "exec_params_ac": {
                    "first_error_stage": "execute",
                    "error": e_ep,
                    "mysql_peer": peer_ep,
                    "recovery_field": f_ep_rec,
                    "recovery_rows": ep_rec["rows_text"] if fmt == 0 else ep_rec["rows"],
                },
                "exec_prepared_ac": {
                    "first_error_stage": "execute",
                    "error": e_ex_ac,
                    "mysql_peer": peer_ex_ac,
                    "recovery_field": f_rec_ac,
                    "recovery_rows": rec_ac["rows_text"] if fmt == 0 else rec_ac["rows"],
                },
                "exec_prepared_tx": {
                    "first_error_stage": "execute",
                    "error": e_ex_tx,
                    "aborted_followup": e_ab_tx,
                    "mysql_peer_during_E": peer_ex_tx,
                    "tx_after_rollback": h.pg_tx_status(pg_conn),
                    "recovery_field": f_rec_tx_p,
                    "recovery_rows": rec_tx_p["rows_text"] if fmt == 0 else rec_tx_p["rows"],
                },
            }
    finally:
        if h.pg_tx_status(pg_conn) in ("T", "E"):
            h.pg_exec(pg_conn, "ROLLBACK")
        h.pg_exec_ok(pg_conn, f"DEALLOCATE {pstmt}")

    return out


def _capture_mysql_error_warnings(
    h: CoexistHarness, mysql_conn: MysqlWireClient, ctx: str
) -> list[list[str | None]]:
    """Read SHOW WARNINGS after MySQL overflow error; verify no unrelated warnings exist."""
    w_rows = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    for row in w_rows:
        h.check(
            len(row) >= 3 and str(row[1]) == "1690",
            f"{ctx} unexpected SHOW WARNINGS row after 1690 overflow: {w_rows}",
        )
    return w_rows


def _assert_mysql_overflow_error(
    h: CoexistHarness,
    res: dict[str, Any],
    *,
    ctx: str,
) -> dict[str, Any]:
    """Assert MySQL overflow ERR 1690/22003 emits zero rows and record whether columns preceded ERR.

    Note: AsterSQL/TiDB rejects signed BIGINT min overflow before sending ColumnDefinition41
    (`columns == []`), whereas MySQL 8.0 emits the 1-column ColumnDefinition41 header before
    failing with ERR 1690/22003 during row evaluation (`rows == []`). Both emit zero data rows;
    if columns precede ERR, validate the full ColumnDefinition41 contract via `abs_assert_mysql_column`.
    """
    if res.get("columns") == []:
        info = abs_assert_mysql_error_no_result(h, res, 1690, "22003", context=ctx)
        info["error_wire_phase"] = "before_columns"
        info["preceding_column"] = None
        return info

    h.check(not res["ok"], f"[{ctx}] expected MySQL overflow error: {res}")
    h.check(res["error_code"] == 1690, f"[{ctx}] expected MySQL error_code=1690: {res}")
    h.check(res["sqlstate"] == "22003", f"[{ctx}] expected MySQL sqlstate=22003: {res}")
    h.check(bool(res["message"]), f"[{ctx}] expected non-empty MySQL error message: {res}")
    h.check(res["rows"] == [], f"[{ctx}] MySQL overflow error must not carry data rows: {res}")
    h.check(len(res["columns"]) == 1, f"[{ctx}] unexpected column count before MySQL ERR: {res}")
    col_norm = abs_assert_mysql_column(h, res["columns"][0], context=f"{ctx}.preceding_col")
    return {
        "error_code": res["error_code"],
        "sqlstate": res["sqlstate"],
        "message": res["message"],
        "column_count": len(res["columns"]),
        "row_count": len(res["rows"]),
        "status_flags": res.get("status_flags", 0),
        "warnings": res.get("warnings", 0),
        "error_wire_phase": "after_columns_during_row_eval",
        "preceding_column": col_norm,
    }


def _eval_mysql_overflow_suite(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    my_stmt_id: int,
    ctx: str,
    *,
    peer_pg: Any | None = None,
    is_local_tidb: bool = True,
) -> dict[str, Any]:
    """Run MySQL signed BIGINT min overflow via COM_QUERY & COM_STMT_EXECUTE (autocommit & BEGIN)."""
    def _run_pg_peer(tag: str) -> dict[str, Any] | None:
        if peer_pg is None:
            return None
        return _pg_peer_neg7_check(h, peer_pg, f"{ctx}.{tag}.pg_peer")

    # 1. COM_QUERY autocommit overflow -> 1690/22003 -> peer PG ok -> recover -7 -> 7
    m_ac_err = mysql_conn.query(MYSQL_CONST_OVERFLOW_SQL)
    e_ac = _assert_mysql_overflow_error(h, m_ac_err, ctx=f"{ctx}.com_query_ac")
    w_ac_err = _capture_mysql_error_warnings(h, mysql_conn, f"{ctx}.com_query_ac")
    pg_peer_ac = _run_pg_peer("com_query_ac")
    m_ac_rec = h.mysql_ok(mysql_conn, MYSQL_VALID_NEG7_SQL)
    h.check(m_ac_rec["rows"] == [["7"]], f"{ctx}.com_query_ac.rec: {m_ac_rec}")
    w_ac_rec = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_ac_rec = abs_assert_mysql_column(
        h,
        m_ac_rec["columns"][0],
        warnings=m_ac_rec["warnings"],
        show_warnings_rows=w_ac_rec,
        context=f"{ctx}.com_query_ac.rec",
    )

    # 2. COM_QUERY explicit BEGIN overflow -> 1690/22003 -> peer PG ok -> in-tx check -> ROLLBACK -> recover
    h.mysql_ok(mysql_conn, "BEGIN")
    m_tx_err = mysql_conn.query(MYSQL_CONST_OVERFLOW_SQL)
    e_tx = _assert_mysql_overflow_error(h, m_tx_err, ctx=f"{ctx}.com_query_tx")
    w_tx_err = _capture_mysql_error_warnings(h, mysql_conn, f"{ctx}.com_query_tx")
    pg_peer_tx = _run_pg_peer("com_query_tx")
    # In MySQL, a statement error inside BEGIN does not abort the transaction (unlike PG 'E').
    m_tx_in_tx = h.mysql_ok(mysql_conn, MYSQL_VALID_NEG7_SQL)
    h.check(m_tx_in_tx["rows"] == [["7"]], f"{ctx}.com_query_tx.in_tx_valid: {m_tx_in_tx}")
    in_tx_status_flags = m_tx_in_tx["status_flags"]
    h.check(
        (in_tx_status_flags & 0x0001) != 0,
        f"{ctx}.com_query_tx expected SERVER_STATUS_IN_TRANS (0x0001) still active: {in_tx_status_flags:#x}",
    )
    rb_res = h.mysql_ok(mysql_conn, "ROLLBACK")
    h.check(
        (rb_res["status_flags"] & 0x0001) == 0,
        f"{ctx}.com_query_tx ROLLBACK must clear IN_TRANS: {rb_res}",
    )
    m_tx_rec = h.mysql_ok(mysql_conn, MYSQL_VALID_NEG7_SQL)
    h.check(m_tx_rec["rows"] == [["7"]], f"{ctx}.com_query_tx.rec: {m_tx_rec}")
    w_tx_rec = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_tx_rec = abs_assert_mysql_column(
        h,
        m_tx_rec["columns"][0],
        warnings=m_tx_rec["warnings"],
        show_warnings_rows=w_tx_rec,
        context=f"{ctx}.com_query_tx.rec",
    )

    # 3. COM_STMT_EXECUTE autocommit overflow -> 1690/22003 -> peer PG ok -> rebind same stmt -7 -> 7
    ex_ac_err = mysql_conn.stmt_execute(my_stmt_id, [(MYSQL_TYPE_LONGLONG, INT8_MIN)])
    e_st_ac = _assert_mysql_overflow_error(h, ex_ac_err, ctx=f"{ctx}.com_stmt_ac")
    w_st_ac_err = _capture_mysql_error_warnings(h, mysql_conn, f"{ctx}.com_stmt_ac")
    pg_peer_st_ac = _run_pg_peer("com_stmt_ac")
    ex_ac_rec = mysql_conn.stmt_execute(my_stmt_id, [(MYSQL_TYPE_LONGLONG, RECOVERY_VAL)])
    h.check(ex_ac_rec["ok"] and ex_ac_rec["rows"] == [["7"]], f"{ctx}.com_stmt_ac.rec: {ex_ac_rec}")
    w_st_ac_rec = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_st_ac_rec = abs_assert_mysql_column(
        h,
        ex_ac_rec["columns"][0],
        warnings=ex_ac_rec["warnings"],
        show_warnings_rows=w_st_ac_rec,
        allow_tidb_plan_cache_skip_warning=is_local_tidb,
        context=f"{ctx}.com_stmt_ac.rec",
    )

    # 4. COM_STMT_EXECUTE explicit BEGIN overflow -> 1690/22003 -> peer PG ok -> in-tx rebind -> ROLLBACK -> rebind
    h.mysql_ok(mysql_conn, "BEGIN")
    ex_tx_err = mysql_conn.stmt_execute(my_stmt_id, [(MYSQL_TYPE_LONGLONG, INT8_MIN)])
    e_st_tx = _assert_mysql_overflow_error(h, ex_tx_err, ctx=f"{ctx}.com_stmt_tx")
    w_st_tx_err = _capture_mysql_error_warnings(h, mysql_conn, f"{ctx}.com_stmt_tx")
    pg_peer_st_tx = _run_pg_peer("com_stmt_tx")
    ex_tx_in_tx = mysql_conn.stmt_execute(my_stmt_id, [(MYSQL_TYPE_LONGLONG, RECOVERY_VAL)])
    h.check(
        ex_tx_in_tx["ok"] and ex_tx_in_tx["rows"] == [["7"]],
        f"{ctx}.com_stmt_tx.in_tx_valid: {ex_tx_in_tx}",
    )
    st_in_tx_flags = ex_tx_in_tx["status_flags"]
    h.check(
        (st_in_tx_flags & 0x0001) != 0,
        f"{ctx}.com_stmt_tx expected IN_TRANS active: {st_in_tx_flags:#x}",
    )
    rb_st = h.mysql_ok(mysql_conn, "ROLLBACK")
    h.check(
        (rb_st["status_flags"] & 0x0001) == 0,
        f"{ctx}.com_stmt_tx ROLLBACK must clear IN_TRANS: {rb_st}",
    )
    ex_tx_rec = mysql_conn.stmt_execute(my_stmt_id, [(MYSQL_TYPE_LONGLONG, RECOVERY_VAL)])
    h.check(ex_tx_rec["ok"] and ex_tx_rec["rows"] == [["7"]], f"{ctx}.com_stmt_tx.rec: {ex_tx_rec}")
    w_st_tx_rec = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_st_tx_rec = abs_assert_mysql_column(
        h,
        ex_tx_rec["columns"][0],
        warnings=ex_tx_rec["warnings"],
        show_warnings_rows=w_st_tx_rec,
        allow_tidb_plan_cache_skip_warning=is_local_tidb,
        context=f"{ctx}.com_stmt_tx.rec",
    )

    return {
        "com_query_ac": {
            "first_error_stage": "com_query",
            "error": e_ac,
            "error_show_warnings": w_ac_err,
            "pg_peer": pg_peer_ac,
            "recovery_column": c_ac_rec,
            "recovery_warnings": m_ac_rec["warnings"],
            "recovery_rows": m_ac_rec["rows"],
        },
        "com_query_tx": {
            "first_error_stage": "com_query_in_tx",
            "error": e_tx,
            "error_show_warnings": w_tx_err,
            "in_tx_status_flags_after_error": in_tx_status_flags,
            "pg_peer": pg_peer_tx,
            "recovery_column": c_tx_rec,
            "recovery_warnings": m_tx_rec["warnings"],
            "recovery_rows": m_tx_rec["rows"],
        },
        "com_stmt_ac": {
            "first_error_stage": "com_stmt_execute",
            "error": e_st_ac,
            "error_show_warnings": w_st_ac_err,
            "pg_peer": pg_peer_st_ac,
            "recovery_column": c_st_ac_rec,
            "recovery_warnings": ex_ac_rec["warnings"],
            "recovery_show_warnings": w_st_ac_rec,
            "recovery_rows": ex_ac_rec["rows"],
        },
        "com_stmt_tx": {
            "first_error_stage": "com_stmt_execute_in_tx",
            "error": e_st_tx,
            "error_show_warnings": w_st_tx_err,
            "in_tx_status_flags_after_error": st_in_tx_flags,
            "pg_peer": pg_peer_st_tx,
            "recovery_column": c_st_tx_rec,
            "recovery_warnings": ex_tx_rec["warnings"],
            "recovery_show_warnings": w_st_tx_rec,
            "recovery_rows": ex_tx_rec["rows"],
        },
    }


def _eval_pg_valid_null_zero_and_int4(
    h: CoexistHarness, pg_conn: Any, ctx: str
) -> dict[str, Any]:
    """Verify PG int4 (23/4/-1) & int8 (20/8/-1) valid bounds, NULL, zero-row, and int4 min overflow."""
    out: dict[str, Any] = {"valid": {}, "null": {}, "zero_row": {}, "int4_overflow": {}}
    for spec in PG_SPECS:
        tname = spec["type_name"]
        oid = spec["oid"]
        max_val = INT4_MAX if tname == "int4" else INT8_MAX
        for style in PG_STYLES:
            key = f"{tname}:{style}"
            # Valid controls: -7, MAX, -MAX
            v_fields: dict[str, dict[str, Any]] = {}
            for lbl, val in (("neg7", RECOVERY_VAL), ("max", max_val), ("neg_max", -max_val)):
                obs = h.pg_exec_ok(pg_conn, _pg_literal_sql(style, spec, val))
                v_fields[lbl] = _assert_pg_valid_abs(h, obs, tname, val, 0, f"{ctx}.{key}.{lbl}")
            out["valid"][key] = v_fields

            # NULL (literal + param text & binary)
            obs_ln = h.pg_exec_ok(pg_conn, _pg_literal_sql(style, spec, None))
            f_ln = _assert_pg_valid_abs(h, obs_ln, tname, None, 0, f"{ctx}.{key}.null_lit")
            p_sql = _pg_param_sql(style, spec)
            obs_pn_b = h.pg_exec_params(
                pg_conn, p_sql, param_types=[oid], param_values=[None], param_formats=[1], result_format=1
            )
            f_pn_b = _assert_pg_valid_abs(h, obs_pn_b, tname, None, 1, f"{ctx}.{key}.null_bin")
            out["null"][key] = {"literal_field": f_ln, "param_binary_field": f_pn_b}

            # Zero-row WHERE 1=0 (literal + param binary)
            obs_lz = h.pg_exec_ok(pg_conn, _pg_literal_sql(style, spec, RECOVERY_VAL, zero_row=True))
            h.check(
                obs_lz["status"] == PGRES_TUPLES_OK and obs_lz["rows"] == [] and len(obs_lz["fields"]) == 1,
                f"{ctx}.{key}.zero_lit: {obs_lz}",
            )
            f_lz = abs_assert_pg_field(h, obs_lz["fields"][0], tname, expected_format=0, context=f"{ctx}.{key}.zero_lit")
            z_sql = _pg_param_sql(style, spec, zero_row=True)
            obs_pz_b = h.pg_exec_params(
                pg_conn,
                z_sql,
                param_types=[oid],
                param_values=[abs_pg_encode_param(tname, RECOVERY_VAL, 1)],
                param_formats=[1],
                result_format=1,
            )
            h.check(
                obs_pz_b["status"] == PGRES_TUPLES_OK and obs_pz_b["rows"] == [] and len(obs_pz_b["fields"]) == 1,
                f"{ctx}.{key}.zero_bin: {obs_pz_b}",
            )
            f_pz_b = abs_assert_pg_field(h, obs_pz_b["fields"][0], tname, expected_format=1, context=f"{ctx}.{key}.zero_bin")
            out["zero_row"][key] = {"literal_field": f_lz, "param_binary_field": f_pz_b}

    # Supplementary PG int4 min (-2147483648) overflow + immediate recovery
    err_i4 = h.pg_exec(pg_conn, _pg_literal_sql("pg_catalog_cast", ABS_PG_INT4_SPEC, INT4_MIN))
    e_i4 = abs_assert_pg_error_no_result(
        h,
        err_i4,
        "22003",
        actual_tx_status=h.pg_tx_status(pg_conn),
        expected_tx_status="I",
        context=f"{ctx}.int4_min_const",
    )
    rec_i4 = h.pg_exec_ok(pg_conn, _pg_literal_sql("pg_catalog_cast", ABS_PG_INT4_SPEC, RECOVERY_VAL))
    f_rec_i4 = _assert_pg_valid_abs(h, rec_i4, "int4", RECOVERY_VAL, 0, f"{ctx}.int4_min_rec")
    out["int4_overflow"] = {"error": e_i4, "recovery_field": f_rec_i4, "recovery_rows": rec_i4["rows_text"]}
    return out


def _eval_mysql_valid_null_zero(
    h: CoexistHarness,
    mysql_conn: MysqlWireClient,
    my_stmt_id: int,
    ctx: str,
    *,
    is_local_tidb: bool = True,
) -> dict[str, Any]:
    """Verify MySQL SIGNED valid boundary controls, NULL, and zero-row WHERE 1=0 descriptions."""
    valid_cols: dict[str, dict[str, Any]] = {}
    for lbl, val in (("neg7", RECOVERY_VAL), ("max", INT8_MAX), ("neg_max", -INT8_MAX)):
        res = h.mysql_ok(mysql_conn, f"SELECT ABS(CAST({val} AS SIGNED)) AS v")
        h.check(res["rows"] == [[str(abs(val))]], f"{ctx}.valid.{lbl}: {res}")
        w = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        valid_cols[lbl] = {
            "column": abs_assert_mysql_column(
                h, res["columns"][0], warnings=res["warnings"], show_warnings_rows=w, context=f"{ctx}.valid.{lbl}"
            ),
            "warnings": res["warnings"],
            "rows": res["rows"],
        }

    # NULL ordinary & prepared
    ord_n = h.mysql_ok(mysql_conn, "SELECT ABS(CAST(NULL AS SIGNED)) AS v")
    h.check(ord_n["rows"] == [[None]], f"{ctx}.null_ord: {ord_n}")
    w_on = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_on = abs_assert_mysql_column(
        h, ord_n["columns"][0], warnings=ord_n["warnings"], show_warnings_rows=w_on, context=f"{ctx}.null_ord"
    )
    prep_n = mysql_conn.stmt_execute(my_stmt_id, [(MYSQL_TYPE_LONGLONG, None)])
    h.check(prep_n["ok"] and prep_n["rows"] == [[None]], f"{ctx}.null_prep: {prep_n}")
    w_pn = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_pn = abs_assert_mysql_column(
        h,
        prep_n["columns"][0],
        warnings=prep_n["warnings"],
        show_warnings_rows=w_pn,
        allow_tidb_plan_cache_skip_warning=is_local_tidb,
        context=f"{ctx}.null_prep",
    )

    # Zero-row WHERE 1=0 ordinary & prepared
    ord_z = h.mysql_ok(mysql_conn, f"SELECT ABS(CAST({RECOVERY_VAL} AS SIGNED)) AS v WHERE 1=0")
    h.check(ord_z["rows"] == [] and len(ord_z["columns"]) == 1, f"{ctx}.zero_ord: {ord_z}")
    w_oz = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
    c_oz = abs_assert_mysql_column(
        h, ord_z["columns"][0], warnings=ord_z["warnings"], show_warnings_rows=w_oz, context=f"{ctx}.zero_ord"
    )
    prep_z = mysql_conn.stmt_prepare("SELECT ABS(CAST(? AS SIGNED)) AS v WHERE 1=0")
    h.check(prep_z["ok"] and prep_z["num_columns"] == 1, f"{ctx}.zero_prep: {prep_z}")
    c_pz_desc = abs_assert_mysql_column(h, prep_z["column_defs"][0], context=f"{ctx}.zero_prep_desc")
    try:
        ex_z = mysql_conn.stmt_execute(prep_z["stmt_id"], [(MYSQL_TYPE_LONGLONG, RECOVERY_VAL)])
        h.check(ex_z["ok"] and ex_z["rows"] == [] and len(ex_z["columns"]) == 1, f"{ctx}.zero_prep_exec: {ex_z}")
        w_pz = h.mysql_ok(mysql_conn, "SHOW WARNINGS")["rows"]
        c_pz_exec = abs_assert_mysql_column(
            h,
            ex_z["columns"][0],
            warnings=ex_z["warnings"],
            show_warnings_rows=w_pz,
            allow_tidb_plan_cache_skip_warning=is_local_tidb,
            context=f"{ctx}.zero_prep_exec",
        )
    finally:
        mysql_conn.stmt_close(prep_z["stmt_id"])

    return {
        "valid": valid_cols,
        "null": {
            "ordinary_column": c_on,
            "ordinary_warnings": ord_n["warnings"],
            "prepared_column": c_pn,
            "prepared_warnings": prep_n["warnings"],
            "prepared_show_warnings": w_pn,
        },
        "zero_row": {
            "ordinary_column": c_oz,
            "ordinary_warnings": ord_z["warnings"],
            "prepared_describe_column": c_pz_desc,
            "prepared_execute_column": c_pz_exec,
            "prepared_warnings": ex_z["warnings"],
            "prepared_show_warnings": w_pz,
        },
    }


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay full PG overflow (const + text/binary param + explicit tx) & valid/null/zero on PG ref."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    try:
        ref_data: dict[str, Any] = {"styles": {}, "valid_null_zero": {}}
        for style in PG_STYLES:
            ref_data["styles"][style] = _eval_pg_const_and_param_overflow(
                h, pg_ref, style, f"ref_ovf_{style}", f"pg_ref.{style}", peer_mysql=None
            )
        ref_data["valid_null_zero"] = _eval_pg_valid_null_zero_and_int4(
            h, pg_ref, "pg_ref.vnz"
        )
        exact_pg = h.mark_pg_reference_replayed("abs_overflow_pg_reference_replay")
        h.record_stage(
            "abs_overflow_reference",
            "pg_reference_replay",
            "pg",
            {
                "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
                "exact_target_180006": exact_pg,
                "const_ext_stages": {
                    s: ref_data["styles"][s]["const_ext_ac"]["first_error_stage"] for s in PG_STYLES
                },
                "param_describe_fields": {
                    s: ref_data["styles"][s]["param_describe_field"] for s in PG_STYLES
                },
            },
            capability=CAPABILITY,
        )
        return ref_data, exact_pg
    finally:
        if h.pg_tx_status(pg_ref) in ("T", "E"):
            try:
                h.pg_exec(pg_ref, "ROLLBACK")
            except Exception as err:
                h.cleanup_errors.append(f"pg_ref rollback: {err}")
        h.close_pg(pg_ref)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay full MySQL overflow (COM_QUERY + COM_STMT_EXECUTE, autocommit & BEGIN) on MySQL ref."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None

    ref_stmt_id: int | None = None
    try:
        prep = my_ref.stmt_prepare(MYSQL_PARAM_SQL)
        h.check(
            prep["ok"] and prep["num_params"] == 1 and prep["num_columns"] == 1,
            f"MySQL ref prepare failed: {prep}",
        )
        ref_stmt_id = prep["stmt_id"]
        prep_col = abs_assert_mysql_column(h, prep["column_defs"][0], context="mysql_ref.prepare_desc")
        ovf = _eval_mysql_overflow_suite(
            h, my_ref, ref_stmt_id, "mysql_ref.ovf", peer_pg=None, is_local_tidb=False
        )
        vnz = _eval_mysql_valid_null_zero(
            h, my_ref, ref_stmt_id, "mysql_ref.vnz", is_local_tidb=False
        )
        h.mark_mysql_reference_replayed("abs_overflow_mysql_reference_replay")
        ref_data = {
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "prepare_column": prep_col,
            "overflow": ovf,
            "valid_null_zero": vnz,
        }
        h.record_stage(
            "abs_overflow_reference",
            "mysql_reference_replay",
            "mysql",
            {
                "version": ref_data["version"],
                "prepare_column": prep_col,
                "com_query_ac_warnings": ovf["com_query_ac"]["error_show_warnings"],
                "com_stmt_ac_warnings": ovf["com_stmt_ac"]["error_show_warnings"],
                "com_query_tx_in_tx_flags": ovf["com_query_tx"]["in_tx_status_flags_after_error"],
            },
            capability=CAPABILITY,
        )
        return ref_data
    finally:
        if ref_stmt_id is not None:
            try:
                my_ref.stmt_close(ref_stmt_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref stmt_close: {err}")
        h.close_mysql(my_ref)


def _run_raw_pg_wire_overflow(
    h: CoexistHarness,
    version: int,
    label: str,
    mysql_m: MysqlWireClient,
    my_stmt_id: int,
    pg_ref: dict[str, Any] | None,
) -> dict[str, Any]:
    """Probe exact Parse/Describe/Bind/Execute first-error stages and Sync-preserves-E on RawPgWire."""
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    results: dict[str, Any] = {"wire_version": label, "const_stage_probe": {}, "param_stage_probes": {}}
    try:
        # 1. Constant overflow: separate Parse, Describe, Bind, Execute each with Sync to pinpoint first error stage
        for style in PG_STYLES:
            const_sql = _pg_literal_sql(style, ABS_PG_INT8_SPEC, INT8_MIN)
            cname = f"wc_{style}"
            stage_hit = ""
            err_fields: dict[str, str] = {}
            parsed_ok = False

            wire.send_msg(b"P", build_parse(cname, const_sql, []))
            wire.send_msg(b"S", b"")
            p_msgs = wire.read_until_ready()
            if any(t == b"E" for t, _ in p_msgs):
                h.check(not any(t in (b"T", b"D") for t, _ in p_msgs), f"{label}.{style} parse err frame: {p_msgs}")
                err_fields = parse_error_fields(next(b for t, b in p_msgs if t == b"E"))
                h.check(err_fields.get("C") == "22003" and p_msgs[-1] == (b"Z", b"I"), f"{label}.{style} parse err: {p_msgs}")
                stage_hit = "parse"
            else:
                h.check([t for t, _ in p_msgs] == [b"1", b"Z"] and p_msgs[-1] == (b"Z", b"I"), f"{label}.{style} parse ok: {p_msgs}")
                parsed_ok = True
                wire.send_msg(b"D", build_describe("S", cname))
                wire.send_msg(b"S", b"")
                d_msgs = wire.read_until_ready()
                if any(t == b"E" for t, _ in d_msgs):
                    h.check(not any(t in (b"T", b"D") for t, _ in d_msgs), f"{label}.{style} desc err: {d_msgs}")
                    err_fields = parse_error_fields(next(b for t, b in d_msgs if t == b"E"))
                    h.check(err_fields.get("C") == "22003" and d_msgs[-1] == (b"Z", b"I"), f"{label}.{style} desc err: {d_msgs}")
                    stage_hit = "describe"
                else:
                    rdesc = parse_row_desc(next(b for t, b in d_msgs if t == b"T"))
                    abs_assert_pg_field(h, rdesc[0], "int8", expected_format=0, context=f"{label}.{style}.const_desc")
                    # Send Bind + Execute + Sync together so unnamed portal stays live through Execute;
                    # presence of BindComplete ('2') before ErrorResponse ('E') distinguishes Bind vs Execute stage.
                    wire.send_msg(b"B", build_bind("", cname, [], [], [0]))
                    wire.send_msg(b"E", build_execute("", 0))
                    wire.send_msg(b"S", b"")
                    be_msgs = wire.read_until_ready()
                    h.check(not any(t in (b"T", b"D") for t, _ in be_msgs), f"{label}.{style} bind/exec err frames: {be_msgs}")
                    err_idx = next(i for i, (t, _) in enumerate(be_msgs) if t == b"E")
                    err_fields = parse_error_fields(be_msgs[err_idx][1])
                    h.check(
                        err_fields.get("C") == "22003" and be_msgs[-1] == (b"Z", b"I"),
                        f"{label}.{style} bind/exec err: {be_msgs}",
                    )
                    bind_completed = any(t == b"2" for t, _ in be_msgs[:err_idx])
                    stage_hit = "execute" if bind_completed else "bind"

            if parsed_ok:
                wire.send_msg(b"C", build_close("S", cname))
                wire.send_msg(b"S", b"")
                c_msgs = wire.read_until_ready()
                h.check(c_msgs[-1] == (b"Z", b"I"), f"{label}.{style} close const stmt: {c_msgs}")

            results["const_stage_probe"][style] = {
                "first_error_stage": stage_hit,
                "error_fields": err_fields,
            }

        # 2. Parameterized overflow (text=0 and binary=1): separate Parse+Describe, BEGIN, Bind, Execute, Sync-preserves-E, 25P02, MySQL peer, ROLLBACK, rebind -7
        param_sql = _pg_param_sql("unqualified", ABS_PG_INT8_SPEC)
        wire.send_msg(b"P", build_parse("w_abs_ovf", param_sql, [OID_INT8]))
        wire.send_msg(b"D", build_describe("S", "w_abs_ovf"))
        wire.send_msg(b"S", b"")
        prep_msgs = wire.read_until_ready()
        h.check([t for t, _ in prep_msgs] == [b"1", b"t", b"T", b"Z"], f"{label} param prep tags: {prep_msgs}")
        p_oids = parse_param_desc(prep_msgs[1][1])
        r_fields = parse_row_desc(prep_msgs[2][1])
        h.check(p_oids == [OID_INT8], f"{label} param_oids: {p_oids}")
        stmt_field = abs_assert_pg_field(h, r_fields[0], "int8", expected_format=0, context=f"{label}.param_stmt_desc")
        ref_desc_field = (
            pg_ref["styles"]["unqualified"]["param_describe_field"] if pg_ref is not None else None
        )
        stmt_desc_diff = abs_compare_pg_field_with_ref(
            h, stmt_field, ref_desc_field, label=f"{label}.param_stmt_desc"
        )
        results["param_describe"] = {
            "param_oids": p_oids,
            "row_desc": stmt_field,
            "ref_diff": stmt_desc_diff,
        }

        for fmt_label, fmt in (("text", 0), ("binary", 1)):
            min_bytes = str(INT8_MIN).encode("utf-8") if fmt == 0 else struct.pack("!q", INT8_MIN)
            ok_bytes = str(RECOVERY_VAL).encode("utf-8") if fmt == 0 else struct.pack("!q", RECOVERY_VAL)
            exp_ok_raw = b"7" if fmt == 0 else struct.pack("!q", 7)

            wire.send_msg(b"Q", b"BEGIN\x00")
            beg = wire.read_until_ready()
            h.check(beg[-1] == (b"Z", b"T"), f"{label}.{fmt_label} BEGIN: {beg}")

            # Send Bind + Execute + Sync; presence of BindComplete ('2') before ErrorResponse ('E')
            # distinguishes Bind-stage vs Execute-stage failure with zero ambiguity.
            wire.send_msg(b"B", build_bind("", "w_abs_ovf", [fmt], [min_bytes], [fmt]))
            wire.send_msg(b"E", build_execute("", 0))
            wire.send_msg(b"S", b"")
            be_msgs = wire.read_until_ready()
            h.check(not any(t in (b"T", b"D") for t, _ in be_msgs), f"{label}.{fmt_label} bind/exec err frames: {be_msgs}")
            err_idx = next(i for i, (t, _) in enumerate(be_msgs) if t == b"E")
            ef = parse_error_fields(be_msgs[err_idx][1])
            h.check(
                ef.get("C") == "22003" and be_msgs[-1] == (b"Z", b"E"),
                f"{label}.{fmt_label} bind/exec err: {be_msgs}",
            )
            p_stage = "execute" if any(t == b"2" for t, _ in be_msgs[:err_idx]) else "bind"

            # Standalone Sync MUST preserve 'E'
            wire.send_msg(b"S", b"")
            sync_msgs = wire.read_until_ready()
            h.check(sync_msgs == [(b"Z", b"E")], f"{label}.{fmt_label} Sync must preserve E: {sync_msgs}")

            # Subsequent query in E MUST fail with 25P02 and stay E (no T/D)
            wire.send_msg(b"Q", b"SELECT abs((-7)::int8) AS v\x00")
            ab_msgs = wire.read_until_ready()
            h.check(not any(t in (b"T", b"D") for t, _ in ab_msgs), f"{label}.{fmt_label} 25P02 frames: {ab_msgs}")
            ab_ef = parse_error_fields(next(b for t, b in ab_msgs if t == b"E"))
            h.check(ab_ef.get("C") == "25P02" and ab_msgs[-1] == (b"Z", b"E"), f"{label}.{fmt_label} 25P02: {ab_msgs}")

            # Peer MySQL succeeds during PG E
            peer_wire = _mysql_peer_neg7_check(h, mysql_m, my_stmt_id, f"{label}.{fmt_label}.mysql_peer")

            # ROLLBACK restores I
            wire.send_msg(b"Q", b"ROLLBACK\x00")
            rb_msgs = wire.read_until_ready()
            h.check(rb_msgs[-1] == (b"Z", b"I"), f"{label}.{fmt_label} ROLLBACK: {rb_msgs}")

            # Rebind same statement with -7 -> Describe('P') + Execute + Sync -> 7 in requested format
            wire.send_msg(b"B", build_bind("", "w_abs_ovf", [fmt], [ok_bytes], [fmt]))
            wire.send_msg(b"D", build_describe("P", ""))
            wire.send_msg(b"E", build_execute("", 0))
            wire.send_msg(b"S", b"")
            ok_msgs = wire.read_until_ready()
            h.check(not any(t == b"E" for t, _ in ok_msgs), f"{label}.{fmt_label} recovery err: {ok_msgs}")
            p_rdesc = parse_row_desc(next(b for t, b in ok_msgs if t == b"T"))
            portal_field = abs_assert_pg_field(
                h, p_rdesc[0], "int8", expected_format=fmt, context=f"{label}.{fmt_label}.recovery_portal"
            )
            data_rows = [parse_data_row(b) for t, b in ok_msgs if t == b"D"]
            h.check(data_rows == [[exp_ok_raw]], f"{label}.{fmt_label} recovery rows: {data_rows}")
            h.check(ok_msgs[-1] == (b"Z", b"I"), f"{label}.{fmt_label} recovery ready: {ok_msgs}")

            results["param_stage_probes"][fmt_label] = {
                "format": fmt,
                "first_error_stage": p_stage,
                "error_fields": ef,
                "sync_after_error": "E",
                "aborted_sqlstate": ab_ef.get("C", ""),
                "mysql_during_pg_E": peer_wire,
                "recovery_portal_field": portal_field,
                "recovery_raw_hex": exp_ok_raw.hex(),
            }

        wire.send_msg(b"C", build_close("S", "w_abs_ovf"))
        wire.send_msg(b"S", b"")
        cls_msgs = wire.read_until_ready()
        h.check(cls_msgs[-1] == (b"Z", b"I"), f"{label} close param stmt: {cls_msgs}")
        return results
    finally:
        h.close_pg_wire(wire)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_16_abs_overflow", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        mysql_m = h.open_mysql(database=db_d)
        pg_init = h.open_pg(dbname=db_d)
        h.configure_rc_isolation(pg_init, mysql_m)

        before_snap = _capture_snapshot_and_mapping(h, pg_init, mysql_m)
        h.record_case(
            "abs_overflow_identity_and_initial_snapshot",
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

        # Replay real reference instances (PG 18.x + MySQL 8.x) if configured
        pg_ref, pg_ref_exact = _replay_pg_reference(h)
        my_ref = _replay_mysql_reference(h)
        both_refs_replayed = pg_ref is not None and my_ref is not None
        both_refs_exact = pg_ref_exact and my_ref is not None

        prep_m = mysql_m.stmt_prepare(MYSQL_PARAM_SQL)
        h.check(
            prep_m["ok"] and prep_m["num_params"] == 1 and prep_m["num_columns"] == 1,
            f"MySQL prepare failed: {prep_m}",
        )
        my_stmt_id = prep_m["stmt_id"]
        my_prep_col = abs_assert_mysql_column(
            h, prep_m["column_defs"][0], context="local.mysql.prepare_desc"
        )
        my_prep_diff = abs_compare_mysql_column_with_ref(
            h,
            my_prep_col,
            my_ref["prepare_column"] if my_ref is not None else None,
            label="local.mysql.prepare_desc",
        )
        h.record_stage(
            "abs_overflow_mysql_prepare",
            "prepare_describe",
            "mysql",
            {"column_def": my_prep_col, "ref_diff": my_prep_diff},
            capability=CAPABILITY,
        )

        business_case_ids: list[str] = []
        try:
            for mode_idx, (mode_label, extra_params) in enumerate(h.protocol_modes()):
                pg_conn = h.open_pg(dbname=db_d, extra_params=extra_params)
                try:
                    # -----------------------------------------------------------------
                    # Business Case 1: P -> M -> P overflow, tx E/25P02/ROLLBACK & rebind
                    # -----------------------------------------------------------------
                    pmp_cid = f"abs_overflow_P_M_P_{mode_label}"
                    pmp_styles: dict[str, Any] = {}
                    pmp_diffs: dict[str, Any] = {}
                    for style in PG_STYLES:
                        res_s = _eval_pg_const_and_param_overflow(
                            h,
                            pg_conn,
                            style,
                            f"loc_pmp_{mode_idx}",
                            f"{pmp_cid}.{style}",
                            peer_mysql=(mysql_m, my_stmt_id),
                        )
                        pmp_styles[style] = res_s
                        ref_pg_s = pg_ref["styles"][style] if pg_ref is not None else None
                        ref_my_v = my_ref["valid_null_zero"]["valid"]["neg7"] if my_ref is not None else None
                        if ref_pg_s is not None:
                            h.check(
                                res_s["const_simple_ac"]["error"]["sqlstate"]
                                == ref_pg_s["const_simple_ac"]["error"]["sqlstate"]
                                == "22003",
                                f"{pmp_cid}.{style} const simple sqlstate ref diff",
                            )
                            h.check(
                                res_s["const_explicit_tx"]["aborted_followup"]["sqlstate"]
                                == ref_pg_s["const_explicit_tx"]["aborted_followup"]["sqlstate"]
                                == "25P02",
                                f"{pmp_cid}.{style} aborted 25P02 ref diff",
                            )
                            h.check(
                                res_s["param_formats"]["binary"]["exec_prepared_tx"]["error"]["sqlstate"]
                                == ref_pg_s["param_formats"]["binary"]["exec_prepared_tx"]["error"]["sqlstate"]
                                == "22003",
                                f"{pmp_cid}.{style} param binary tx sqlstate ref diff",
                            )
                        pmp_diffs[style] = {
                            "const_ext_stage_delta": {
                                "local": res_s["const_ext_ac"]["first_error_stage"],
                                "ref": ref_pg_s["const_ext_ac"]["first_error_stage"] if ref_pg_s else "",
                            },
                            "param_desc_and_peer_mysql": abs_compare_four_endpoints(
                                h,
                                label=f"{pmp_cid}.{style}.desc_and_peer",
                                pg_local_field=res_s["param_describe_field"],
                                pg_ref_field=ref_pg_s["param_describe_field"] if ref_pg_s else None,
                                mysql_local_col=res_s["const_explicit_tx"]["mysql_peer_during_E"]["ordinary_column"],
                                mysql_ref_col=ref_my_v["column"] if ref_my_v else None,
                                mysql_local_warnings=res_s["const_explicit_tx"]["mysql_peer_during_E"]["ordinary_warnings"],
                                mysql_ref_warnings=ref_my_v["warnings"] if ref_my_v else 0,
                                pg_local_value=res_s["const_explicit_tx"]["recovery_rows"],
                                pg_ref_value=ref_pg_s["const_explicit_tx"]["recovery_rows"] if ref_pg_s else None,
                                mysql_local_value=res_s["const_explicit_tx"]["mysql_peer_during_E"]["ordinary_rows"],
                                mysql_ref_value=ref_my_v["rows"] if ref_my_v else None,
                            ),
                            "binary_recovery_field": abs_compare_pg_field_with_ref(
                                h,
                                res_s["param_formats"]["binary"]["exec_prepared_tx"]["recovery_field"],
                                (
                                    ref_pg_s["param_formats"]["binary"]["exec_prepared_tx"]["recovery_field"]
                                    if ref_pg_s
                                    else None
                                ),
                                label=f"{pmp_cid}.{style}.bin_tx_recovery",
                            ),
                        }
                        h.record_stage(
                            pmp_cid,
                            f"style_{style}",
                            "dual",
                            {"diff": pmp_diffs[style]},
                            capability=CAPABILITY,
                        )

                    h.record_case(
                        pmp_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "styles": pmp_styles,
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

                    # -----------------------------------------------------------------
                    # Business Case 2: Reverse M -> P -> M overflow, 1690/22003 & rebind
                    # -----------------------------------------------------------------
                    mpm_cid = f"abs_overflow_M_P_M_{mode_label}"
                    m_res = _eval_mysql_overflow_suite(
                        h, mysql_m, my_stmt_id, f"{mpm_cid}.mysql", peer_pg=pg_conn, is_local_tidb=True
                    )
                    ref_my_ovf = my_ref["overflow"] if my_ref is not None else None
                    ref_pg_vnz = pg_ref["valid_null_zero"] if pg_ref is not None else None
                    if ref_my_ovf is not None:
                        for sub in ("com_query_ac", "com_query_tx", "com_stmt_ac", "com_stmt_tx"):
                            h.check(
                                m_res[sub]["error"]["error_code"] == ref_my_ovf[sub]["error"]["error_code"] == 1690
                                and m_res[sub]["error"]["sqlstate"] == ref_my_ovf[sub]["error"]["sqlstate"] == "22003",
                                f"{mpm_cid}.{sub} MySQL error ref diff",
                            )
                        h.check(
                            (m_res["com_query_tx"]["in_tx_status_flags_after_error"] & 0x0001)
                            == (ref_my_ovf["com_query_tx"]["in_tx_status_flags_after_error"] & 0x0001)
                            == 0x0001,
                            f"{mpm_cid} MySQL IN_TRANS status flag ref diff",
                        )

                    mpm_diffs = {
                        "com_query_recovery_and_pg_int4_peer": abs_compare_four_endpoints(
                            h,
                            label=f"{mpm_cid}.com_query_and_pg_int4",
                            pg_local_field=m_res["com_query_tx"]["pg_peer"]["int4_field"],
                            pg_ref_field=(
                                ref_pg_vnz["valid"]["int4:pg_catalog_cast"]["neg7"] if ref_pg_vnz else None
                            ),
                            mysql_local_col=m_res["com_query_tx"]["recovery_column"],
                            mysql_ref_col=ref_my_ovf["com_query_tx"]["recovery_column"] if ref_my_ovf else None,
                            mysql_local_warnings=m_res["com_query_tx"]["recovery_warnings"],
                            mysql_ref_warnings=ref_my_ovf["com_query_tx"]["recovery_warnings"] if ref_my_ovf else 0,
                            pg_local_value=m_res["com_query_tx"]["pg_peer"]["int4_rows"],
                            pg_ref_value=[["7"]] if ref_pg_vnz else None,
                            mysql_local_value=m_res["com_query_tx"]["recovery_rows"],
                            mysql_ref_value=ref_my_ovf["com_query_tx"]["recovery_rows"] if ref_my_ovf else None,
                        ),
                        "com_stmt_recovery_and_pg_int8_peer": abs_compare_four_endpoints(
                            h,
                            label=f"{mpm_cid}.com_stmt_and_pg_int8",
                            pg_local_field=m_res["com_stmt_tx"]["pg_peer"]["int8_field"],
                            pg_ref_field=(
                                ref_pg_vnz["valid"]["int8:unqualified"]["neg7"] if ref_pg_vnz else None
                            ),
                            mysql_local_col=m_res["com_stmt_tx"]["recovery_column"],
                            mysql_ref_col=ref_my_ovf["com_stmt_tx"]["recovery_column"] if ref_my_ovf else None,
                            mysql_local_warnings=m_res["com_stmt_tx"]["recovery_warnings"],
                            mysql_ref_warnings=ref_my_ovf["com_stmt_tx"]["recovery_warnings"] if ref_my_ovf else 0,
                            mysql_local_show_warnings=m_res["com_stmt_tx"]["recovery_show_warnings"],
                            allow_tidb_plan_cache_skip_warning=True,
                            pg_local_value=m_res["com_stmt_tx"]["pg_peer"]["int8_rows"],
                            pg_ref_value=[["7"]] if ref_pg_vnz else None,
                            mysql_local_value=m_res["com_stmt_tx"]["recovery_rows"],
                            mysql_ref_value=ref_my_ovf["com_stmt_tx"]["recovery_rows"] if ref_my_ovf else None,
                        ),
                        "error_wire_phase_delta": {
                            "com_query_ac": {
                                "local": m_res["com_query_ac"]["error"]["error_wire_phase"],
                                "ref": (
                                    ref_my_ovf["com_query_ac"]["error"]["error_wire_phase"]
                                    if ref_my_ovf
                                    else ""
                                ),
                            },
                            "com_stmt_ac": {
                                "local": m_res["com_stmt_ac"]["error"]["error_wire_phase"],
                                "ref": (
                                    ref_my_ovf["com_stmt_ac"]["error"]["error_wire_phase"]
                                    if ref_my_ovf
                                    else ""
                                ),
                            },
                        },
                        "error_show_warnings_delta": {
                            "com_query_ac_local": m_res["com_query_ac"]["error_show_warnings"],
                            "com_query_ac_ref": (
                                ref_my_ovf["com_query_ac"]["error_show_warnings"] if ref_my_ovf else None
                            ),
                            "com_stmt_ac_local": m_res["com_stmt_ac"]["error_show_warnings"],
                            "com_stmt_ac_ref": (
                                ref_my_ovf["com_stmt_ac"]["error_show_warnings"] if ref_my_ovf else None
                            ),
                        },
                    }
                    h.record_stage(
                        mpm_cid,
                        "mysql_overflow_and_pg_isolation",
                        "dual",
                        {"diffs": mpm_diffs},
                        capability=CAPABILITY,
                    )
                    h.record_case(
                        mpm_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "mysql": m_res,
                            "four_endpoint_diffs": mpm_diffs,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(mpm_cid)

                    # -----------------------------------------------------------------
                    # Business Case 3: Valid int4/int8 bounds, NULL, zero-row & int4 min
                    # -----------------------------------------------------------------
                    vnz_cid = f"abs_overflow_null_zero_desc_{mode_label}"
                    pg_vnz = _eval_pg_valid_null_zero_and_int4(h, pg_conn, f"{vnz_cid}.pg")
                    my_vnz = _eval_mysql_valid_null_zero(
                        h, mysql_m, my_stmt_id, f"{vnz_cid}.mysql", is_local_tidb=True
                    )
                    ref_my_vnz = my_ref["valid_null_zero"] if my_ref is not None else None
                    vnz_diffs = {
                        "int4_null_bin_and_mysql_null": abs_compare_four_endpoints(
                            h,
                            label=f"{vnz_cid}.int4_null_bin",
                            pg_local_field=pg_vnz["null"]["int4:pg_catalog_cast"]["param_binary_field"],
                            pg_ref_field=(
                                ref_pg_vnz["null"]["int4:pg_catalog_cast"]["param_binary_field"]
                                if ref_pg_vnz
                                else None
                            ),
                            mysql_local_col=my_vnz["null"]["prepared_column"],
                            mysql_ref_col=ref_my_vnz["null"]["prepared_column"] if ref_my_vnz else None,
                            mysql_local_warnings=my_vnz["null"]["prepared_warnings"],
                            mysql_ref_warnings=ref_my_vnz["null"]["prepared_warnings"] if ref_my_vnz else 0,
                            mysql_local_show_warnings=my_vnz["null"]["prepared_show_warnings"],
                            allow_tidb_plan_cache_skip_warning=True,
                            pg_local_value=None,
                            pg_ref_value=None,
                            mysql_local_value=None,
                            mysql_ref_value=None,
                        ),
                        "int8_zero_bin_and_mysql_zero": abs_compare_four_endpoints(
                            h,
                            label=f"{vnz_cid}.int8_zero_bin",
                            pg_local_field=pg_vnz["zero_row"]["int8:pg_catalog_cast"]["param_binary_field"],
                            pg_ref_field=(
                                ref_pg_vnz["zero_row"]["int8:pg_catalog_cast"]["param_binary_field"]
                                if ref_pg_vnz
                                else None
                            ),
                            mysql_local_col=my_vnz["zero_row"]["prepared_execute_column"],
                            mysql_ref_col=(
                                ref_my_vnz["zero_row"]["prepared_execute_column"] if ref_my_vnz else None
                            ),
                            mysql_local_warnings=my_vnz["zero_row"]["prepared_warnings"],
                            mysql_ref_warnings=ref_my_vnz["zero_row"]["prepared_warnings"] if ref_my_vnz else 0,
                            mysql_local_show_warnings=my_vnz["zero_row"]["prepared_show_warnings"],
                            allow_tidb_plan_cache_skip_warning=True,
                            pg_local_value=0,
                            pg_ref_value=0 if ref_pg_vnz else None,
                            mysql_local_value=0,
                            mysql_ref_value=0 if ref_my_vnz else None,
                        ),
                    }
                    if ref_pg_vnz is not None:
                        h.check(
                            pg_vnz["int4_overflow"]["error"]["sqlstate"]
                            == ref_pg_vnz["int4_overflow"]["error"]["sqlstate"]
                            == "22003",
                            f"{vnz_cid} PG int4 min overflow ref diff",
                        )
                    h.record_stage(
                        vnz_cid,
                        "valid_null_zero_and_int4_diff",
                        "dual",
                        {"diffs": vnz_diffs},
                        capability=CAPABILITY,
                    )
                    h.record_case(
                        vnz_cid,
                        {
                            "mode": mode_label,
                            "negotiated_protocol": h.pq.protocol_version(pg_conn),
                            "pg": pg_vnz,
                            "mysql": my_vnz,
                            "four_endpoint_diffs": vnz_diffs,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=both_refs_replayed,
                        exact_reference_replayed=both_refs_exact,
                    )
                    business_case_ids.append(vnz_cid)
                finally:
                    if h.pg_tx_status(pg_conn) in ("T", "E"):
                        try:
                            h.pg_exec(pg_conn, "ROLLBACK")
                        except Exception as err:
                            h.cleanup_errors.append(f"pg_conn rollback ({mode_label}): {err}")
                    h.close_pg(pg_conn)

            # RawPgWire v3.0 & v3.2 exact Parse/Describe/Bind/Execute stage & Sync-preserves-E probe
            for ver, lbl in ((PROTOCOL_VERSION_30, "wire_3.0"), (PROTOCOL_VERSION_32, "wire_3.2")):
                wire_res = _run_raw_pg_wire_overflow(h, ver, lbl, mysql_m, my_stmt_id, pg_ref)
                h.record_case(
                    f"abs_overflow_raw_pg_{lbl}",
                    wire_res,
                    category="probe",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=pg_ref is not None,
                    exact_reference_replayed=pg_ref_exact,
                    cleanup_verified=True,
                )

            # Final snapshot & independent post-run clean state check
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
                "session state drifted during ABS overflow execution",
            )
            indep_clean = _verify_independent_clean_state(h)
            h.mark_cleanup_verified(business_case_ids)
            h.record_case(
                "abs_overflow_final_clean_state",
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
                "task_id": "pg20_16_abs_overflow",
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
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    main()
