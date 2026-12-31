# Copyright 2026 AsterSQL.
"""Task 19: PG pg_typeof regtype introspection vs MySQL name-policy rejection (1305/42000).

Verifies over real dual-entry TCP listeners (system libpq + RawPgWire + real MySQL wire):
- Same-server identity across independent PG connections A, B (distinct backend_pid) and MySQL M,
  capturing role/privilege/encoding/timezone/search_path/sql_mode/isolation, bidirectional mapping
  between PG `public.t` and MySQL `D.t` (`[(1, 10)]`) with sentinel `E.t` (`[(1, 90)]`), and
  confirming no user-defined routine shadows `pg_typeof` on either entry.
- PostgreSQL `pg_typeof` (FUNC-SYS-TYPEOF):
  * Unqualified and `pg_catalog.pg_typeof` on `1::int4` and `NULL::int4` (plus `WHERE false`
    zero-row RowDescription check) across libpq `default`/`3.0`/`3.2` x Simple & Extended
    (text `0` and binary `1` result formats): always non-NULL `regtype` (`oid=2206`, `size=4`,
    `mod=-1`, `table=0`, `attribute=0`), text `"integer"`, binary `00000017` (OID 23 big-endian).
  * Prepared statement `SELECT pg_typeof($1::int4) AS v` (`ParameterDescription=[23]` vs result
    `RowDescription oid=2206`): rebinds `1 -> NULL -> 2` across all 4 `(in_fmt, out_fmt)` combos
    without changing result type identity; explicitly distinguishes named prepared object reuse
    from plan-cache observability; immediately re-verifies PG roles/privileges/settings and
    `public.t`/`D.t`/`E.t` after `NULL` rebind.
  * RawPgWire `3.0` and `3.2`: exact `[1, t, T, Z]`, `ParameterDescription=[23]`,
    `RowDescription oid=2206/size=4/mod=-1`, `Describe('P')` format agreement, binary `DataRow`
    `00000017` for `NULL` param, strict `[E, Z]` for `SELECT pg_typeof() AS v` (`42883`), and
    `Close('S')`.
  * PG boundary errors: `SELECT pg_typeof() AS v` (`42883`) across Simple, Extended, and explicit
    `BEGIN -> E -> 25P02 -> ROLLBACK -> recovery`, plus `SELECT pg_typeof('bad'::int4) AS v`
    (`22P02`) proving argument cast errors survive introspection with zero pseudo-success frames.
- MySQL name-policy rejection (no exposure of PG builtin):
  * `SELECT pg_typeof(1) AS v`, `SELECT pg_typeof(NULL) AS v`, and parameterized
    `SELECT pg_typeof(?) AS v` over `COM_QUERY`, `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`, and
    explicit `BEGIN -> error -> ROLLBACK -> recovery`: must return `error_code=1305`,
    `sqlstate="42000"`, strictly `!= 1064` (not a syntax error), zero pseudo-success columns/rows,
    with clean same-connection recovery (`SELECT 1 AS v`, `D.t`/`E.t` intact).
- Bidirectional cross-entry interleaving (`PG -> MySQL -> PG` and `MySQL -> PG -> MySQL`) mixing
  constants and prepared rebind across PG A, PG B, and MySQL M.
- Dual-connection PG 18 and MySQL 8 reference replay & differential comparison, plus independent
  post-run cleanup verification.
"""
from __future__ import annotations

import json
from pathlib import Path
import signal
import sys
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg20_coexist_common import (  # noqa: E402
    MYSQL_TYPE_LONG,
    OID_INT4,
    OID_REGTYPE,
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
    MysqlWireClient,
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

TASK_ID = "pg20_19_pg_typeof"
CAPABILITY = "FUNC-SYS-TYPEOF"

INT4_OID_BIN_HEX = "00000017"  # 23 big-endian 4-byte regtype OID
INT4_OID_BIN_BYTES = (23).to_bytes(4, "big")
PG_FIELD_KEYS: tuple[str, ...] = (
    "name",
    "oid",
    "size",
    "mod",
    "format",
    "table",
    "attribute",
)


def _assert_pg_regtype_field(
    h: CoexistHarness,
    field: dict[str, Any],
    *,
    expected_format: int = 0,
    expected_name: str = "v",
    stage: str = "",
) -> dict[str, Any]:
    prefix = f"[{stage}] " if stage else ""
    h.check(field["name"] == expected_name, f"{prefix}PG field name mismatch: {field}")
    h.check(
        field["oid"] == OID_REGTYPE,
        f"{prefix}PG result OID must be regtype(2206), NOT param OID 23: {field}",
    )
    h.check(field["size"] == 4, f"{prefix}PG regtype typlen must be 4: {field}")
    h.check(field["mod"] == -1, f"{prefix}PG regtype typmod must be -1: {field}")
    h.check(
        field["format"] == expected_format,
        f"{prefix}PG field format expected {expected_format}: {field}",
    )
    h.check(
        field["table"] == 0 and field["attribute"] == 0,
        f"{prefix}PG expression field must have table=0, attribute=0: {field}",
    )
    return {k: field[k] for k in PG_FIELD_KEYS}


def _assert_pg_regtype_int4(
    h: CoexistHarness,
    obs: dict[str, Any],
    *,
    result_format: int = 0,
    stage: str = "",
) -> dict[str, Any]:
    prefix = f"[{stage}] " if stage else ""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}expected PGRES_TUPLES_OK: {obs}")
    h.check(len(obs["fields"]) == 1, f"{prefix}expected 1 column: {obs}")
    meta = _assert_pg_regtype_field(
        h, obs["fields"][0], expected_format=result_format, stage=stage
    )
    h.check(
        len(obs["rows"]) == 1 and len(obs["rows"][0]) == 1,
        f"{prefix}expected 1x1 result row: {obs}",
    )
    h.check(
        obs["rows"][0][0] is not None and obs["rows_text"][0][0] is not None,
        f"{prefix}pg_typeof result MUST be non-NULL even for NULL::int4 input: {obs}",
    )
    if result_format == 0:
        h.check(obs["rows_text"] == [["integer"]], f"{prefix}text value mismatch: {obs}")
        h.check(
            obs["rows"] == [[b"integer".hex()]],
            f"{prefix}text raw payload mismatch: {obs}",
        )
    else:
        h.check(
            obs["rows"] == [[INT4_OID_BIN_HEX]],
            f"{prefix}binary regtype payload must be 00000017 (OID 23): {obs}",
        )
        h.check(
            obs["rows_text"] == [[INT4_OID_BIN_HEX]],
            f"{prefix}binary rows_text mismatch: {obs}",
        )
    return {
        "command": obs["command"],
        "cmd_tuples": obs["cmd_tuples"],
        "row_count": len(obs["rows"]),
        "col_count": len(obs["fields"]),
        "field": meta,
        "text_val": obs["rows_text"][0][0],
        "raw_hex": obs["rows"][0][0],
    }


def _assert_pg_regtype_zero_rows(
    h: CoexistHarness, obs: dict[str, Any], *, stage: str = ""
) -> dict[str, Any]:
    prefix = f"[{stage}] " if stage else ""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}expected PGRES_TUPLES_OK: {obs}")
    h.check(len(obs["fields"]) == 1, f"{prefix}expected 1 column: {obs}")
    meta = _assert_pg_regtype_field(h, obs["fields"][0], expected_format=0, stage=stage)
    h.check(obs["rows"] == [] and obs["rows_text"] == [], f"{prefix}expected 0 rows: {obs}")
    return {
        "command": obs["command"],
        "row_count": 0,
        "col_count": 1,
        "field": meta,
    }


def _assert_pg_error_clean(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_sqlstate: str,
    stage: str,
) -> dict[str, Any]:
    h.check(obs["status"] == PGRES_FATAL_ERROR, f"{stage}: expected PGRES_FATAL_ERROR: {obs}")
    h.check(
        obs["errors"].get("C") == expected_sqlstate,
        f"{stage}: expected PG SQLSTATE {expected_sqlstate}: {obs}",
    )
    h.check(bool(obs["errors"].get("M")), f"{stage}: PG error message empty: {obs}")
    h.check(obs["fields"] == [], f"{stage}: pseudo-success fields on PG error: {obs}")
    h.check(obs["rows"] == [], f"{stage}: pseudo-success rows on PG error: {obs}")
    h.check(obs["command"] == "", f"{stage}: pseudo-success command tag on PG error: {obs}")
    return {
        "stage": stage,
        "sqlstate": obs["errors"].get("C", ""),
        "severity": obs["errors"].get("S", ""),
        "message": obs["errors"].get("M", ""),
    }


def _assert_mysql_name_policy_reject(
    h: CoexistHarness, res: dict[str, Any], stage: str
) -> dict[str, Any]:
    h.check(not res["ok"], f"{stage}: MySQL MUST reject pg_typeof: {res}")
    h.check(
        res["error_code"] != 1064,
        f"{stage}: MySQL rejection must be name-policy error, NOT syntax error 1064: {res}",
    )
    h.check(
        res["error_code"] == 1305,
        f"{stage}: expected MySQL error_code=1305 (FUNCTION does not exist): {res}",
    )
    h.check(
        res["sqlstate"] == "42000",
        f"{stage}: expected MySQL sqlstate=42000: {res}",
    )
    h.check(bool(res["message"]), f"{stage}: MySQL error message empty: {res}")
    h.check(
        res["columns"] == [] and res["rows"] == [],
        f"{stage}: pseudo-success columns/rows present on MySQL error: {res}",
    )
    return {
        "stage": stage,
        "error_code": res["error_code"],
        "sqlstate": res["sqlstate"],
        "message": res["message"],
        "status_flags": res["status_flags"],
        "warnings": res["warnings"],
        "not_syntax_error_1064": True,
    }


def _mysql_prepared_expect_name_policy_err(
    h: CoexistHarness,
    m: MysqlWireClient,
    sql: str,
    params: list[tuple[int, Any]] | None,
    stage: str,
) -> tuple[str, dict[str, Any]]:
    prep = m.stmt_prepare(sql)
    if not prep["ok"]:
        diag = _assert_mysql_name_policy_reject(h, prep, f"{stage}.com_stmt_prepare")
        return "com_stmt_prepare", diag
    stmt_id = prep["stmt_id"]
    try:
        ex = m.stmt_execute(stmt_id, params or [])
        diag = _assert_mysql_name_policy_reject(h, ex, f"{stage}.com_stmt_execute")
        return "com_stmt_execute", diag
    finally:
        m.stmt_close(stmt_id)


def _assert_mysql_recovery(
    h: CoexistHarness, m: MysqlWireClient, stage: str
) -> dict[str, Any]:
    rec = h.mysql_ok(m, "SELECT 1 AS v")
    h.check(rec["rows"] == [["1"]], f"{stage}: MySQL recovery SELECT 1 failed: {rec}")
    h.check(rec["warnings"] == 0, f"{stage}: unexpected MySQL recovery warnings: {rec}")
    cols = mysql_col_meta(rec)
    h.check(len(cols) == 1 and cols[0]["name"] == "v", f"{stage}: MySQL recovery cols: {cols}")
    return {
        "rows": rec["rows"],
        "warnings": rec["warnings"],
        "status_flags": rec["status_flags"],
        "column_meta": cols[0],
    }


def _check_no_shadow_objects_pg(
    h: CoexistHarness, pg_conn: Any, stage: str
) -> dict[str, Any]:
    # Confirm no user-defined routine named pg_typeof exists outside pg_catalog.
    user_proc = h.pg_exec_ok(
        pg_conn,
        "SELECT n.nspname, p.proname "
        "FROM pg_catalog.pg_proc p "
        "JOIN pg_catalog.pg_namespace n ON p.pronamespace = n.oid "
        "WHERE p.proname = 'pg_typeof' AND n.nspname <> 'pg_catalog'",
    )["rows_text"]
    h.check(
        user_proc == [],
        f"{stage}: unexpected user-defined PG pg_typeof shadowing builtin: {user_proc}",
    )
    return {"user_pg_proc_shadow": user_proc}


def _check_no_shadow_objects_mysql(
    h: CoexistHarness, m: MysqlWireClient, stage: str
) -> dict[str, Any]:
    my_routines = h.mysql_ok(
        m,
        "SELECT ROUTINE_SCHEMA, ROUTINE_NAME, ROUTINE_TYPE "
        "FROM information_schema.routines "
        "WHERE LOWER(ROUTINE_NAME) = 'pg_typeof'",
    )["rows"]
    h.check(
        my_routines == [],
        f"{stage}: unexpected MySQL user routine shadowing pg_typeof: {my_routines}",
    )
    return {"mysql_routines_shadow": my_routines}


def _pg_role_and_table_snapshot(
    h: CoexistHarness, pg_conn: Any, stage: str
) -> dict[str, Any]:
    ctx = h.capture_pg_session_context(pg_conn)
    roles = h.pg_exec_ok(
        pg_conn, "SELECT session_user, current_user, current_role"
    )["rows_text"][0]
    t_rows = h.pg_read_ordered_rows(pg_conn, "public.t")
    h.check(
        t_rows["rows_text"] == [["1", "10"]],
        f"{stage}: PG public.t mismatch: {t_rows}",
    )
    h.check(ctx["tx_status"] == "I", f"{stage}: expected PG tx_status=I: {ctx}")
    return {
        "backend_pid": ctx["backend_pid"],
        "current_database": ctx["current_database"],
        "current_schema": ctx["current_schema"],
        "roles": roles,
        "search_path": ctx["search_path"],
        "transaction_isolation": ctx["transaction_isolation"],
        "timezone": ctx["timezone"],
        "client_encoding": ctx["client_encoding"],
        "tx_status": ctx["tx_status"],
        "public_t_rows": t_rows["rows_text"],
    }


def _full_snapshot(
    h: CoexistHarness, pg_a: Any, pg_b: Any, m: MysqlWireClient, stage: str
) -> dict[str, Any]:
    snap_a = _pg_role_and_table_snapshot(h, pg_a, f"{stage}.pg_a")
    snap_b = _pg_role_and_table_snapshot(h, pg_b, f"{stage}.pg_b")
    my_ctx = h.capture_mysql_session_context(m)
    my_d = h.mysql_read_ordered_rows(m, h.db_d, "t")
    my_e = h.mysql_read_ordered_rows(m, h.db_e, "t")
    h.check(my_d["rows"] == [["1", "10"]], f"{stage}: MySQL D.t mismatch: {my_d}")
    h.check(my_e["rows"] == [["1", "90"]], f"{stage}: MySQL E.t sentinel mismatch: {my_e}")
    return {
        "pg_a": snap_a,
        "pg_b": snap_b,
        "mysql": {
            "connection_id": my_ctx["connection_id"],
            "current_user": my_ctx["current_user"],
            "database": my_ctx["database"],
            "transaction_isolation": my_ctx["transaction_isolation"],
            "autocommit": my_ctx["autocommit"],
            "sql_mode": my_ctx["sql_mode"],
            "time_zone": my_ctx["time_zone"],
            "character_set_client": my_ctx["character_set_client"],
            "d_t_rows": my_d["rows"],
            "e_t_rows": my_e["rows"],
        },
    }


def _compare_pg_regtype_with_ref(
    h: CoexistHarness,
    local_obs: dict[str, Any],
    ref_obs: dict[str, Any] | None,
    *,
    label: str,
) -> dict[str, Any]:
    if ref_obs is None:
        return {"compared": False, "reason": "pg_reference_missing", "label": label}
    for k in PG_FIELD_KEYS:
        h.check(
            local_obs["field"][k] == ref_obs["field"][k],
            f"PG ref field '{k}' mismatch ({label}): local={local_obs['field']} ref={ref_obs['field']}",
        )
    h.check(
        local_obs["text_val"] == ref_obs["text_val"]
        and local_obs["raw_hex"] == ref_obs["raw_hex"]
        and local_obs["row_count"] == ref_obs["row_count"],
        f"PG ref value mismatch ({label}): local={local_obs} ref={ref_obs}",
    )
    deltas = {
        k: {"local": local_obs["field"][k], "ref": ref_obs["field"][k]}
        for k in PG_FIELD_KEYS
        if local_obs["field"][k] != ref_obs["field"][k]
    }
    return {
        "compared": True,
        "label": label,
        "ref_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
        "field_deltas": deltas,
    }


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay all frozen pg_typeof scenarios on real PG 18 reference using two independent sessions."""
    ref_a = h.open_pg_reference()
    if ref_a is None:
        return None, False
    ref_b = h.open_pg_reference_extra()
    h.check(ref_b is not None, "PG reference second connection failed")
    try:
        shadow = _check_no_shadow_objects_pg(h, ref_a, "pg_ref.shadow")
        ref_b_before = h.pg_exec_ok(ref_b, "SELECT pg_typeof(1::int4) AS v")
        _assert_pg_regtype_int4(h, ref_b_before, result_format=0, stage="pg_ref.peer_before")

        static_forms = [
            ("unqual_int4", "SELECT pg_typeof(1::int4) AS v"),
            ("unqual_null_int4", "SELECT pg_typeof(NULL::int4) AS v"),
            ("qual_int4", "SELECT pg_catalog.pg_typeof(1::int4) AS v"),
            ("qual_null_int4", "SELECT pg_catalog.pg_typeof(NULL::int4) AS v"),
        ]
        static_results: dict[str, Any] = {}
        for idx, (label, sql) in enumerate(static_forms):
            q_obs = _assert_pg_regtype_int4(
                h, h.pg_exec_ok(ref_a, sql), result_format=0, stage=f"pg_ref.simple.{label}"
            )
            z_obs = _assert_pg_regtype_zero_rows(
                h,
                h.pg_exec_ok(ref_a, f"{sql} WHERE false"),
                stage=f"pg_ref.zero.{label}",
            )
            sname = f"ref_typeof_s_{idx}"
            prep = h.pg_prepare(ref_a, sname, sql)
            h.check(prep["status"] == PGRES_COMMAND_OK, f"pg_ref prepare {label}: {prep}")
            desc = h.pg_describe_prepared(ref_a, sname)
            h.check(desc["status"] == PGRES_COMMAND_OK, f"pg_ref describe {label}: {desc}")
            desc_meta = _assert_pg_regtype_field(
                h, desc["fields"][0], expected_format=0, stage=f"pg_ref.desc.{label}"
            )
            p0 = _assert_pg_regtype_int4(
                h,
                h.pg_exec_prepared(ref_a, sname, [], result_format=0),
                result_format=0,
                stage=f"pg_ref.prep0.{label}",
            )
            p1 = _assert_pg_regtype_int4(
                h,
                h.pg_exec_prepared(ref_a, sname, [], result_format=1),
                result_format=1,
                stage=f"pg_ref.prep1.{label}",
            )
            static_results[label] = {
                "simple": q_obs,
                "zero_rows": z_obs,
                "describe_field": desc_meta,
                "prepared_text": p0,
                "prepared_bin": p1,
            }

        # Prepared rebind 1 -> NULL -> 2 across all 4 (in_fmt, out_fmt) combinations
        rb_name = "ref_typeof_rebind"
        prep_rb = h.pg_prepare(
            ref_a, rb_name, "SELECT pg_typeof($1::int4) AS v", param_types=[OID_INT4]
        )
        h.check(prep_rb["status"] == PGRES_COMMAND_OK, f"pg_ref rebind prepare: {prep_rb}")
        desc_rb = h.pg_describe_prepared(ref_a, rb_name)
        h.check(desc_rb["status"] == PGRES_COMMAND_OK, f"pg_ref rebind describe: {desc_rb}")
        rb_desc_meta = _assert_pg_regtype_field(
            h, desc_rb["fields"][0], expected_format=0, stage="pg_ref.rebind_desc"
        )
        rebind_results: dict[str, Any] = {}
        for in_fmt in (0, 1):
            for out_fmt in (0, 1):
                seq = []
                for val in (1, None, 2):
                    if val is None:
                        pval = None
                    elif in_fmt == 0:
                        pval = str(val)
                    else:
                        pval = val.to_bytes(4, "big", signed=True)
                    obs = _assert_pg_regtype_int4(
                        h,
                        h.pg_exec_prepared(
                            ref_a,
                            rb_name,
                            param_values=[pval],
                            param_formats=[in_fmt],
                            result_format=out_fmt,
                        ),
                        result_format=out_fmt,
                        stage=f"pg_ref.rebind.in{in_fmt}.out{out_fmt}.{val}",
                    )
                    seq.append({"bound": val, "obs": obs})
                rebind_results[f"in{in_fmt}_out{out_fmt}"] = seq

        # Arity error 42883 (Simple, Extended, BEGIN->E->25P02->ROLLBACK->recover)
        err_q = _assert_pg_error_clean(
            h, h.pg_exec(ref_a, "SELECT pg_typeof() AS v"), "42883", "pg_ref.arity_simple"
        )
        h.check(h.pg_tx_status(ref_a) == "I", "pg_ref: tx_status after autocommit 42883")
        err_p_raw = h.pg_prepare(ref_a, "ref_typeof_bad", "SELECT pg_typeof() AS v")
        if err_p_raw["status"] != PGRES_FATAL_ERROR:
            err_p_raw = h.pg_exec_prepared(ref_a, "ref_typeof_bad", [])
        err_p = _assert_pg_error_clean(h, err_p_raw, "42883", "pg_ref.arity_extended")

        h.pg_exec_ok(ref_a, "BEGIN")
        err_tx = _assert_pg_error_clean(
            h, h.pg_exec(ref_a, "SELECT pg_typeof() AS v"), "42883", "pg_ref.arity_tx"
        )
        h.check(h.pg_tx_status(ref_a) == "E", "pg_ref: tx_status expected E after 42883")
        err_25p02 = _assert_pg_error_clean(
            h, h.pg_exec(ref_a, "SELECT 1 AS v"), "25P02", "pg_ref.in_error_25P02"
        )
        # Peer ref_b remains completely unaffected
        _assert_pg_regtype_int4(
            h,
            h.pg_exec_ok(ref_b, "SELECT pg_typeof(NULL::int4) AS v"),
            result_format=0,
            stage="pg_ref.peer_during_tx_err",
        )
        h.pg_exec_ok(ref_a, "ROLLBACK")
        h.check(h.pg_tx_status(ref_a) == "I", "pg_ref: tx_status expected I after ROLLBACK")
        rec_42883 = _assert_pg_regtype_int4(
            h,
            h.pg_exec_ok(ref_a, "SELECT pg_typeof(1::int4) AS v"),
            result_format=0,
            stage="pg_ref.arity_recover",
        )

        # Argument cast error 22P02 survives pg_typeof
        h.pg_exec_ok(ref_a, "BEGIN")
        err_22p02 = _assert_pg_error_clean(
            h,
            h.pg_exec(ref_a, "SELECT pg_typeof('bad'::int4) AS v"),
            "22P02",
            "pg_ref.bad_cast_22P02",
        )
        h.check(h.pg_tx_status(ref_a) == "E", "pg_ref: tx_status expected E after 22P02")
        h.pg_exec_ok(ref_a, "ROLLBACK")
        h.check(h.pg_tx_status(ref_a) == "I", "pg_ref: tx_status expected I after 22P02 ROLLBACK")

        exact_pg = h.mark_pg_reference_replayed("t19_pg_reference_replay")
        results = {
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": exact_pg,
            "shadow": shadow,
            "static": static_results,
            "rebind_describe_field": rb_desc_meta,
            "rebind": rebind_results,
            "errors": {
                "arity_simple": err_q,
                "arity_extended": err_p,
                "arity_tx": err_tx,
                "in_error_25p02": err_25p02,
                "arity_recovered": rec_42883,
                "bad_cast_22p02": err_22p02,
            },
        }
        h.record_stage(
            "t19_reference", "pg_dual_conn_replay", "pg", results, capability=CAPABILITY
        )
        return results, exact_pg
    finally:
        for conn in (ref_a, ref_b):
            if conn is not None:
                try:
                    if h.pg_tx_status(conn) in ("T", "E"):
                        h.pg_exec(conn, "ROLLBACK")
                except Exception as err:
                    h.cleanup_errors.append(f"t19_pg_ref_rollback: {err}")
        if ref_b is not None:
            h.close_pg(ref_b)
        h.close_pg(ref_a)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay all frozen MySQL pg_typeof rejection & recovery probes on real MySQL 8 reference."""
    ref_a = h.open_mysql_reference()
    if ref_a is None:
        return None
    ref_b = h.open_mysql_reference_extra()
    h.check(ref_b is not None, "MySQL reference second connection failed")
    ref_db = f"pg20_ref_t19_{h.server_pid}_{h.mysql_port}"
    created_db = False
    try:
        h.mysql_ok(ref_a, f"CREATE DATABASE `{ref_db}`")
        created_db = True
        h.check(ref_a.init_db(ref_db)["ok"], f"my_ref ref_a init_db({ref_db}) failed")
        h.check(ref_b.init_db(ref_db)["ok"], f"my_ref ref_b init_db({ref_db}) failed")

        shadow = _check_no_shadow_objects_mysql(h, ref_a, "my_ref.shadow")
        ref_b_before = _assert_mysql_recovery(h, ref_b, "my_ref.peer_before")

        cases: dict[str, Any] = {}
        for label, sql, param in [
            ("int_arg", "SELECT pg_typeof(1) AS v", (MYSQL_TYPE_LONG, 1)),
            ("null_arg", "SELECT pg_typeof(NULL) AS v", (MYSQL_TYPE_LONG, None)),
        ]:
            q_diag = _assert_mysql_name_policy_reject(
                h, ref_a.query(sql), f"my_ref.{label}.com_query"
            )
            q_rec = _assert_mysql_recovery(h, ref_a, f"my_ref.{label}.com_query_rec")

            p_stage, p_diag = _mysql_prepared_expect_name_policy_err(
                h, ref_a, sql, [], f"my_ref.{label}.const_prep"
            )
            p_rec = _assert_mysql_recovery(h, ref_a, f"my_ref.{label}.const_prep_rec")

            bp_stage, bp_diag = _mysql_prepared_expect_name_policy_err(
                h,
                ref_a,
                "SELECT pg_typeof(?) AS v",
                [param],
                f"my_ref.{label}.bind_prep",
            )
            bp_rec = _assert_mysql_recovery(h, ref_a, f"my_ref.{label}.bind_prep_rec")

            h.mysql_ok(ref_a, "BEGIN")
            tx_diag = _assert_mysql_name_policy_reject(
                h, ref_a.query(sql), f"my_ref.{label}.tx_query"
            )
            _assert_mysql_recovery(h, ref_b, f"my_ref.{label}.peer_during_tx")
            h.mysql_ok(ref_a, "ROLLBACK")
            tx_rec = _assert_mysql_recovery(h, ref_a, f"my_ref.{label}.tx_rec")

            cases[label] = {
                "sql": sql,
                "com_query": q_diag,
                "com_query_recovered": q_rec,
                "prepared_stage": p_stage,
                "prepared": p_diag,
                "prepared_recovered": p_rec,
                "bind_prepared_stage": bp_stage,
                "bind_prepared": bp_diag,
                "bind_prepared_recovered": bp_rec,
                "tx_query": tx_diag,
                "tx_recovered": tx_rec,
            }

        h.mark_mysql_reference_replayed("t19_mysql_reference_replay")
        results = {
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "database": ref_db,
            "shadow": shadow,
            "peer_before": ref_b_before,
            "cases": cases,
        }
        h.record_stage(
            "t19_reference", "mysql_dual_conn_replay", "mysql", results, capability=CAPABILITY
        )
        return results
    finally:
        for conn in (ref_a, ref_b):
            if conn is not None:
                try:
                    conn.query("ROLLBACK")
                except Exception as err:
                    h.cleanup_errors.append(f"t19_my_ref_rollback: {err}")
        if created_db:
            try:
                h.mysql_ok(ref_a, f"DROP DATABASE IF EXISTS `{ref_db}`")
                chk = h.mysql_ok(
                    ref_a,
                    "SELECT SCHEMA_NAME FROM information_schema.schemata "
                    f"WHERE SCHEMA_NAME = '{ref_db}'",
                )
                if chk["rows"]:
                    h.cleanup_errors.append(f"mysql_ref db still exists: {ref_db}")
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref drop db failed: {err}")
        if ref_b is not None:
            h.close_mysql(ref_b)
        h.close_mysql(ref_a)


def _run_raw_pg_wire_case(
    h: CoexistHarness,
    *,
    db_d: str,
    version: int,
    ver_label: str,
    case_id: str,
    pg_ref: dict[str, Any] | None,
    exact_pg: bool,
) -> None:
    wire = h.open_pg_wire(db_d, version=version)
    try:
        stmt_name = f"w_to_{ver_label.replace('.', '_')}"
        wire.send_msg(b"P", build_parse(stmt_name, "SELECT pg_typeof($1::int4) AS v", []))
        wire.send_msg(b"D", build_describe("S", stmt_name))
        wire.send_msg(b"S", b"")
        p_msgs = wire.read_until_ready()
        h.check(
            [t for t, _ in p_msgs] == [b"1", b"t", b"T", b"Z"],
            f"{case_id}: expected [1, t, T, Z], got {p_msgs}",
        )
        h.check(p_msgs[-1] == (b"Z", b"I"), f"{case_id}: expected Z('I'): {p_msgs}")
        p_oids = parse_param_desc(p_msgs[1][1])
        r_fields = parse_row_desc(p_msgs[2][1])
        h.check(
            p_oids == [OID_INT4],
            f"{case_id}: ParameterDescription must be [23] (int4), got {p_oids}",
        )
        h.check(len(r_fields) == 1, f"{case_id}: RowDescription count mismatch: {r_fields}")
        desc_meta = _assert_pg_regtype_field(
            h, r_fields[0], expected_format=0, stage=f"{case_id}.describe_stmt"
        )
        h.check(
            p_oids[0] == OID_INT4 and desc_meta["oid"] == OID_REGTYPE,
            f"{case_id}: param OID 23 vs result OID 2206 invariant violated",
        )

        # Bind + Describe('P') + Execute + Sync across 1, NULL, 2 in both text(0) and binary(1)
        wire_rebind: list[dict[str, Any]] = []
        for out_fmt in (0, 1):
            for val in (1, None, 2):
                pval = None if val is None else str(val).encode("utf-8")
                wire.send_msg(b"B", build_bind("", stmt_name, [0], [pval], [out_fmt]))
                wire.send_msg(b"D", build_describe("P", ""))
                wire.send_msg(b"E", build_execute("", 0))
                wire.send_msg(b"S", b"")
                ex_msgs = wire.read_until_ready()
                h.check(
                    [t for t, _ in ex_msgs] == [b"2", b"T", b"D", b"C", b"Z"],
                    f"{case_id}: rebind({val}, fmt={out_fmt}) expected [2, T, D, C, Z], got {ex_msgs}",
                )
                h.check(ex_msgs[-1] == (b"Z", b"I"), f"{case_id}: expected Z('I'): {ex_msgs}")
                portal_fields = parse_row_desc(ex_msgs[1][1])
                h.check(len(portal_fields) == 1, f"{case_id}: portal fields: {portal_fields}")
                portal_meta = _assert_pg_regtype_field(
                    h,
                    portal_fields[0],
                    expected_format=out_fmt,
                    stage=f"{case_id}.describe_portal.fmt{out_fmt}.{val}",
                )
                row_cells = parse_data_row(ex_msgs[2][1])
                expected_bytes = b"integer" if out_fmt == 0 else INT4_OID_BIN_BYTES
                h.check(
                    row_cells == [expected_bytes],
                    f"{case_id}: DataRow({val}, fmt={out_fmt}) expected [{expected_bytes!r}], got {row_cells!r}",
                )
                wire_rebind.append(
                    {
                        "bound": val,
                        "out_fmt": out_fmt,
                        "portal_field": portal_meta,
                        "payload_hex": row_cells[0].hex() if row_cells[0] is not None else None,
                    }
                )

        # Arity error must send strictly [E, Z('I')] with no T or D pseudo-success frames
        wire.send_msg(b"P", build_parse(f"{stmt_name}_bad", "SELECT pg_typeof() AS v", []))
        wire.send_msg(b"S", b"")
        bad_msgs = wire.read_until_ready()
        h.check(
            [t for t, _ in bad_msgs] == [b"E", b"Z"],
            f"{case_id}: arity error expected [E, Z], got {bad_msgs}",
        )
        bad_err = parse_error_fields(bad_msgs[0][1])
        h.check(bad_err.get("C") == "42883", f"{case_id}: arity SQLSTATE mismatch: {bad_err}")
        h.check(bad_msgs[1] == (b"Z", b"I"), f"{case_id}: arity ReadyForQuery mismatch: {bad_msgs}")

        # Explicit BEGIN -> arity error -> Z('E') -> ROLLBACK -> Z('I') -> recovery
        wire.send_msg(b"Q", b"BEGIN\x00")
        beg_msgs = wire.read_until_ready()
        h.check(beg_msgs[-1] == (b"Z", b"T"), f"{case_id}: BEGIN expected Z('T'): {beg_msgs}")

        wire.send_msg(b"P", build_parse("", "SELECT pg_typeof() AS v", []))
        wire.send_msg(b"B", build_bind("", "", [], [], []))
        wire.send_msg(b"E", build_execute("", 0))
        wire.send_msg(b"S", b"")
        tx_bad_msgs = wire.read_until_ready()
        tx_tags = [t for t, _ in tx_bad_msgs]
        h.check(
            b"E" in tx_tags and b"T" not in tx_tags and b"D" not in tx_tags and b"C" not in tx_tags,
            f"{case_id}: tx arity error had pseudo-success frames: {tx_bad_msgs}",
        )
        tx_err_body = next(b for t, b in tx_bad_msgs if t == b"E")
        h.check(
            parse_error_fields(tx_err_body).get("C") == "42883",
            f"{case_id}: tx arity SQLSTATE mismatch: {tx_bad_msgs}",
        )
        h.check(
            tx_bad_msgs[-1] == (b"Z", b"E"),
            f"{case_id}: tx arity expected Z('E'): {tx_bad_msgs}",
        )

        wire.send_msg(b"Q", b"ROLLBACK\x00")
        rb_msgs = wire.read_until_ready()
        h.check(rb_msgs[-1] == (b"Z", b"I"), f"{case_id}: ROLLBACK expected Z('I'): {rb_msgs}")

        wire.send_msg(b"C", build_close("S", stmt_name))
        wire.send_msg(b"S", b"")
        cls_msgs = wire.read_until_ready()
        h.check(
            [t for t, _ in cls_msgs] == [b"3", b"Z"] and cls_msgs[-1] == (b"Z", b"I"),
            f"{case_id}: Close('S') expected [3, Z('I')], got {cls_msgs}",
        )

        ref_cmp = None
        if pg_ref is not None:
            ref_desc = pg_ref["rebind_describe_field"]
            for k in PG_FIELD_KEYS:
                h.check(
                    desc_meta[k] == ref_desc[k],
                    f"{case_id}: RawPgWire describe field '{k}' mismatch vs PG ref: {desc_meta} vs {ref_desc}",
                )
            h.check(
                bad_err.get("C") == pg_ref["errors"]["arity_extended"]["sqlstate"],
                f"{case_id}: RawPgWire arity SQLSTATE mismatch vs PG ref",
            )
            ref_cmp = {
                "compared": True,
                "ref_version_num": pg_ref["server_version_num"],
                "describe_field_deltas": {},
                "arity_sqlstate_match": True,
            }

        h.record_stage(
            case_id,
            "raw_wire_lifecycle",
            "pg",
            {
                "protocol_version": ver_label,
                "param_oids": p_oids,
                "describe_stmt_field": desc_meta,
                "rebind_runs": wire_rebind,
                "arity_tags": ["E", "Z"],
                "arity_sqlstate": bad_err.get("C"),
                "ref_comparison": ref_cmp,
            },
            capability=CAPABILITY,
        )
        h.record_case(
            case_id,
            {
                "protocol_version": ver_label,
                "param_oids": p_oids,
                "row_desc": desc_meta,
                "null_param_binary_hex": INT4_OID_BIN_BYTES.hex(),
                "arity_tags": ["E", "Z"],
                "arity_sqlstate": bad_err.get("C"),
                "ref_comparison": ref_cmp,
            },
            category="business",
            capability=CAPABILITY,
            dialect="pg",
            local_passed=True,
            reference_replayed=pg_ref is not None,
            exact_reference_replayed=exact_pg,
        )
    finally:
        h.close_pg_wire(wire)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        TASK_ID, pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        # ------------------------------------------------------------------
        # 0. Same-server identity, bidirectional mapping & no-shadow probe
        # ------------------------------------------------------------------
        pg_a = h.open_pg(db_d)
        pg_b = h.open_pg(db_d)
        m = h.open_mysql(db_d)
        h.configure_rc_isolation(pg_a, m)
        h.pg_exec_ok(pg_b, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.check(
            h.pg_exec_ok(pg_b, "SHOW transaction_isolation")["rows_text"] == [["read committed"]],
            "pg_b isolation level must be read committed",
        )

        pg_a_ctx = h.capture_pg_session_context(pg_a)
        pg_b_ctx = h.capture_pg_session_context(pg_b)
        my_ctx = h.capture_mysql_session_context(m)
        h.check(
            pg_a_ctx["backend_pid"] != pg_b_ctx["backend_pid"],
            f"PG A and B must be distinct physical connections: A={pg_a_ctx['backend_pid']} B={pg_b_ctx['backend_pid']}",
        )
        h.check(
            pg_a_ctx["current_database"] == db_d
            and pg_a_ctx["current_schema"] == "public"
            and pg_b_ctx["current_database"] == db_d
            and pg_b_ctx["current_schema"] == "public",
            f"PG A/B db/schema mismatch: A={pg_a_ctx} B={pg_b_ctx}",
        )
        h.check(
            pg_a_ctx["tx_status"] == "I" and pg_b_ctx["tx_status"] == "I",
            f"PG A/B initial tx_status must be I: A={pg_a_ctx} B={pg_b_ctx}",
        )
        h.check(
            my_ctx["database"] == db_d
            and my_ctx["transaction_isolation"] == "READ-COMMITTED"
            and my_ctx["autocommit"] == "1",
            f"MySQL M initial context mismatch: {my_ctx}",
        )

        # Verify catalog tables & no user-defined routine shadowing pg_typeof
        my_tables = h.mysql_ok(
            m,
            "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
            f"WHERE TABLE_SCHEMA IN ('{db_d}', '{db_e}') AND TABLE_NAME = 't' "
            "ORDER BY TABLE_SCHEMA, TABLE_NAME",
        )["rows"]
        h.check(
            my_tables == sorted([[db_d, "t"], [db_e, "t"]]),
            f"catalog mapping mismatch: {my_tables}",
        )
        pg_shadow = _check_no_shadow_objects_pg(h, pg_a, "init.pg_shadow")
        my_shadow = _check_no_shadow_objects_mysql(h, m, "init.my_shadow")

        # Verify initial state before any modification, then bidirectional mapping proof
        pg_init = h.pg_read_ordered_rows(pg_a, "public.t")
        h.check(pg_init["rows_text"] == [["1", "10"]], f"initial PG public.t: {pg_init}")
        table_oid = pg_init["fields"][1]["table"]
        h.check(table_oid > 0, f"PG public.t table OID must be > 0: {pg_init['fields']}")
        h.check(
            h.mysql_read_ordered_rows(m, db_d, "t")["rows"] == [["1", "10"]],
            "initial MySQL D.t must be [(1, 10)]",
        )
        h.check(
            h.mysql_read_ordered_rows(m, db_e, "t")["rows"] == [["1", "90"]],
            "initial MySQL E.t sentinel must be [(1, 90)]",
        )

        upd_pg = h.pg_exec_ok(pg_a, "UPDATE public.t SET v = 19 WHERE id = 1")
        h.check(
            upd_pg["cmd_tuples"] == "1",
            f"bidirectional PG UPDATE cmd_tuples mismatch: {upd_pg}",
        )
        h.check(
            h.mysql_read_ordered_rows(m, db_d, "t")["rows"] == [["1", "19"]],
            "bidirectional PG->MySQL mapping failed on D.t",
        )
        h.check(
            h.mysql_read_ordered_rows(m, db_e, "t")["rows"] == [["1", "90"]],
            "sentinel E.t disturbed during PG->MySQL mapping check",
        )
        upd_my = h.mysql_ok(m, f"UPDATE `{db_d}`.`t` SET v = 10 WHERE id = 1")
        h.check(upd_my["affected_rows"] == 1, f"bidirectional MySQL restore failed: {upd_my}")
        h.check(
            h.pg_read_ordered_rows(pg_a, "public.t")["rows_text"] == [["1", "10"]],
            "bidirectional MySQL->PG A restore mismatch",
        )
        h.check(
            h.pg_read_ordered_rows(pg_b, "public.t")["rows_text"] == [["1", "10"]],
            "bidirectional MySQL->PG B restore mismatch",
        )
        h.check(
            h.mysql_read_ordered_rows(m, db_e, "t")["rows"] == [["1", "90"]],
            "sentinel E.t disturbed after restore",
        )

        snap_before = _full_snapshot(h, pg_a, pg_b, m, "snapshot_before")
        h.record_case(
            "identity-and-snapshot-before",
            {
                "server_pid": server_pid,
                "pg_port": pg_port,
                "mysql_port": mysql_port,
                "pg_a_context": pg_a_ctx,
                "pg_b_context": pg_b_ctx,
                "mysql_context": my_ctx,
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
        # 1. Dual-reference replay (PG 18 & MySQL 8)
        # ------------------------------------------------------------------
        pg_ref, exact_pg = _replay_pg_reference(h)
        my_ref = _replay_mysql_reference(h)
        pg_ref_ok = pg_ref is not None
        my_ref_ok = my_ref is not None

        # ------------------------------------------------------------------
        # 2. PG static unqualified & pg_catalog.pg_typeof + prepared rebind + arity 42883
        #    across all libpq protocol modes (default, 3.0, 3.2)
        # ------------------------------------------------------------------
        static_forms = [
            ("unqual_int4", "SELECT pg_typeof(1::int4) AS v"),
            ("unqual_null_int4", "SELECT pg_typeof(NULL::int4) AS v"),
            ("qual_int4", "SELECT pg_catalog.pg_typeof(1::int4) AS v"),
            ("qual_null_int4", "SELECT pg_catalog.pg_typeof(NULL::int4) AS v"),
        ]
        for mode_idx, (mode_name, extra_params) in enumerate(h.protocol_modes()):
            pg_conn = h.open_pg(db_d, extra_params=extra_params)
            try:
                h.pg_exec_ok(pg_conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                mode_proto = h.pq.protocol_version(pg_conn)
                mode_roles_before = _pg_role_and_table_snapshot(
                    h, pg_conn, f"mode_{mode_name}.before"
                )

                for idx, (label, sql) in enumerate(static_forms):
                    cid = f"pg-typeof-{label}-{mode_name}"
                    # Simple Q (text) + zero-row metadata check
                    q_obs = _assert_pg_regtype_int4(
                        h,
                        h.pg_exec_ok(pg_conn, sql),
                        result_format=0,
                        stage=f"{cid}.simple",
                    )
                    z_obs = _assert_pg_regtype_zero_rows(
                        h,
                        h.pg_exec_ok(pg_conn, f"{sql} WHERE false"),
                        stage=f"{cid}.zero_rows",
                    )

                    # Extended PQprepare + PQdescribePrepared + PQexecPrepared (text & binary)
                    sname = f"typeof_s_{mode_idx}_{idx}"
                    prep = h.pg_prepare(pg_conn, sname, sql)
                    h.check(prep["status"] == PGRES_COMMAND_OK, f"{cid}: prepare failed: {prep}")
                    desc = h.pg_describe_prepared(pg_conn, sname)
                    h.check(desc["status"] == PGRES_COMMAND_OK, f"{cid}: describe failed: {desc}")
                    h.check(len(desc["fields"]) == 1, f"{cid}: describe col count: {desc}")
                    desc_meta = _assert_pg_regtype_field(
                        h, desc["fields"][0], expected_format=0, stage=f"{cid}.describe"
                    )

                    p0_obs = _assert_pg_regtype_int4(
                        h,
                        h.pg_exec_prepared(pg_conn, sname, [], result_format=0),
                        result_format=0,
                        stage=f"{cid}.prep_text",
                    )
                    p1_obs = _assert_pg_regtype_int4(
                        h,
                        h.pg_exec_prepared(pg_conn, sname, [], result_format=1),
                        result_format=1,
                        stage=f"{cid}.prep_bin",
                    )

                    ref_static = pg_ref["static"][label] if pg_ref is not None else None
                    ref_cmp = {
                        "simple": _compare_pg_regtype_with_ref(
                            h,
                            q_obs,
                            ref_static["simple"] if ref_static else None,
                            label=f"{cid}.simple",
                        ),
                        "prepared_text": _compare_pg_regtype_with_ref(
                            h,
                            p0_obs,
                            ref_static["prepared_text"] if ref_static else None,
                            label=f"{cid}.prepared_text",
                        ),
                        "prepared_bin": _compare_pg_regtype_with_ref(
                            h,
                            p1_obs,
                            ref_static["prepared_bin"] if ref_static else None,
                            label=f"{cid}.prepared_bin",
                        ),
                    }
                    h.record_stage(
                        cid,
                        "static_simple_and_extended",
                        "pg",
                        {
                            "sql": sql,
                            "protocol_version": mode_proto,
                            "simple": q_obs,
                            "zero_rows": z_obs,
                            "describe_field": desc_meta,
                            "prepared_text": p0_obs,
                            "prepared_bin": p1_obs,
                            "ref_comparison": ref_cmp,
                        },
                        capability=CAPABILITY,
                    )
                    h.record_case(
                        cid,
                        {
                            "sql": sql,
                            "protocol_mode": mode_name,
                            "protocol_version": mode_proto,
                            "field": q_obs["field"],
                            "text_val": q_obs["text_val"],
                            "bin_hex": p1_obs["raw_hex"],
                            "ref_comparison": ref_cmp,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="pg",
                        local_passed=True,
                        reference_replayed=pg_ref_ok,
                        exact_reference_replayed=exact_pg,
                    )

                # Prepared rebind: SELECT pg_typeof($1::int4) AS v with 1 -> NULL -> 2 (text & binary)
                # Prepares the named statement ONCE and reuses it across all 4 (in_fmt, out_fmt) x 3 runs.
                rebind_stmt = f"typeof_rebind_{mode_idx}"
                prep_rb = h.pg_prepare(
                    pg_conn,
                    rebind_stmt,
                    "SELECT pg_typeof($1::int4) AS v",
                    param_types=[OID_INT4],
                )
                h.check(
                    prep_rb["status"] == PGRES_COMMAND_OK,
                    f"rebind prepare ({mode_name}): {prep_rb}",
                )
                desc_rb = h.pg_describe_prepared(pg_conn, rebind_stmt)
                h.check(
                    desc_rb["status"] == PGRES_COMMAND_OK,
                    f"rebind describe ({mode_name}): {desc_rb}",
                )
                h.check(len(desc_rb["fields"]) == 1, f"rebind describe fields: {desc_rb}")
                desc_rb_meta = _assert_pg_regtype_field(
                    h, desc_rb["fields"][0], expected_format=0, stage=f"rebind_desc_{mode_name}"
                )
                h.check(
                    OID_INT4 == 23 and desc_rb_meta["oid"] == 2206,
                    "param OID 23 must remain distinct from result regtype OID 2206",
                )

                exec_counter = 0
                for in_fmt in (0, 1):
                    for out_fmt in (0, 1):
                        cid = f"pg-typeof-rebind-in{in_fmt}-out{out_fmt}-{mode_name}"
                        rebind_seq: list[dict[str, Any]] = []
                        null_post_check: dict[str, Any] | None = None
                        ref_seq = (
                            pg_ref["rebind"][f"in{in_fmt}_out{out_fmt}"]
                            if pg_ref is not None
                            else None
                        )
                        for step_idx, val in enumerate((1, None, 2)):
                            if val is None:
                                pval = None
                            elif in_fmt == 0:
                                pval = str(val)
                            else:
                                pval = val.to_bytes(4, "big", signed=True)
                            obs_rb = _assert_pg_regtype_int4(
                                h,
                                h.pg_exec_prepared(
                                    pg_conn,
                                    rebind_stmt,
                                    param_values=[pval],
                                    param_formats=[in_fmt],
                                    result_format=out_fmt,
                                ),
                                result_format=out_fmt,
                                stage=f"{cid}.step{step_idx}.{val}",
                            )
                            exec_counter += 1
                            ref_cmp = _compare_pg_regtype_with_ref(
                                h,
                                obs_rb,
                                ref_seq[step_idx]["obs"] if ref_seq else None,
                                label=f"{cid}.step{step_idx}",
                            )
                            rebind_seq.append(
                                {
                                    "bound": val,
                                    "param_oid": OID_INT4,
                                    "in_fmt": in_fmt,
                                    "out_fmt": out_fmt,
                                    "prepared_object_reused": exec_counter > 1,
                                    "plan_cache_hit_observability": "not_exposed_on_pg_wire_distinguished_from_prepared_reuse",
                                    "obs": obs_rb,
                                    "ref_comparison": ref_cmp,
                                }
                            )
                            # After rebinding NULL, explicitly re-verify same role/privileges,
                            # settings, and D.t/E.t table values on PG and MySQL.
                            if val is None:
                                after_null_pg = _pg_role_and_table_snapshot(
                                    h, pg_conn, f"{cid}.after_null_pg"
                                )
                                h.check(
                                    after_null_pg["roles"] == mode_roles_before["roles"]
                                    and after_null_pg["current_database"] == mode_roles_before["current_database"]
                                    and after_null_pg["current_schema"] == mode_roles_before["current_schema"]
                                    and after_null_pg["search_path"] == mode_roles_before["search_path"]
                                    and after_null_pg["transaction_isolation"] == mode_roles_before["transaction_isolation"]
                                    and after_null_pg["public_t_rows"] == [["1", "10"]],
                                    f"{cid}: role/setting/table drift after NULL rebind: before={mode_roles_before} after={after_null_pg}",
                                )
                                peer_d = h.mysql_read_ordered_rows(m, db_d, "t")["rows"]
                                peer_e = h.mysql_read_ordered_rows(m, db_e, "t")["rows"]
                                h.check(
                                    peer_d == [["1", "10"]] and peer_e == [["1", "90"]],
                                    f"{cid}: D.t/E.t drift after NULL rebind: D={peer_d} E={peer_e}",
                                )
                                null_post_check = {
                                    "pg_snapshot": after_null_pg,
                                    "mysql_d_t": peer_d,
                                    "mysql_e_t": peer_e,
                                }

                        h.record_stage(
                            cid,
                            "prepared_rebind_sequence",
                            "pg",
                            {
                                "stmt_name": rebind_stmt,
                                "param_oid": OID_INT4,
                                "describe_field": desc_rb_meta,
                                "prepared_reuse_vs_plan_cache": {
                                    "prepared_object_reused": True,
                                    "total_execs_on_same_stmt": exec_counter,
                                    "plan_cache_hit_direct_counter": "not_exposed_on_pg_dialect",
                                },
                                "sequence": rebind_seq,
                                "post_null_rebind_check": null_post_check,
                            },
                            capability=CAPABILITY,
                        )
                        h.record_case(
                            cid,
                            {
                                "stmt_name": rebind_stmt,
                                "protocol_mode": mode_name,
                                "param_oid": OID_INT4,
                                "result_oid": desc_rb_meta["oid"],
                                "in_fmt": in_fmt,
                                "out_fmt": out_fmt,
                                "prepared_object_reused": True,
                                "plan_cache_hit_distinguished": True,
                                "post_null_rebind_verified": null_post_check is not None,
                                "sequence": [
                                    {
                                        "bound": s["bound"],
                                        "raw_hex": s["obs"]["raw_hex"],
                                        "oid": s["obs"]["field"]["oid"],
                                    }
                                    for s in rebind_seq
                                ],
                            },
                            category="business",
                            capability=CAPABILITY,
                            dialect="pg",
                            local_passed=True,
                            reference_replayed=pg_ref_ok,
                            exact_reference_replayed=exact_pg,
                        )

                # PG arity error 42883 (Simple, Extended, explicit BEGIN -> E -> 25P02 -> ROLLBACK)
                # plus argument cast error 22P02
                err_cid = f"pg-typeof-arity-42883-{mode_name}"
                err_q = _assert_pg_error_clean(
                    h,
                    h.pg_exec(pg_conn, "SELECT pg_typeof() AS v"),
                    "42883",
                    f"{err_cid}.simple",
                )
                h.check(h.pg_tx_status(pg_conn) == "I", f"{err_cid}: expected tx I after simple err")

                err_p_raw = h.pg_prepare(
                    pg_conn, f"typeof_bad_{mode_idx}", "SELECT pg_typeof() AS v"
                )
                ext_stage = "parse_prepare"
                if err_p_raw["status"] != PGRES_FATAL_ERROR:
                    ext_stage = "execute_prepared"
                    err_p_raw = h.pg_exec_prepared(pg_conn, f"typeof_bad_{mode_idx}", [])
                err_p = _assert_pg_error_clean(
                    h, err_p_raw, "42883", f"{err_cid}.{ext_stage}"
                )
                h.check(h.pg_tx_status(pg_conn) == "I", f"{err_cid}: expected tx I after ext err")

                h.pg_exec_ok(pg_conn, "BEGIN")
                err_tx = _assert_pg_error_clean(
                    h,
                    h.pg_exec(pg_conn, "SELECT pg_typeof() AS v"),
                    "42883",
                    f"{err_cid}.tx",
                )
                h.check(h.pg_tx_status(pg_conn) == "E", f"{err_cid}: expected tx E after 42883")
                err_25p02 = _assert_pg_error_clean(
                    h,
                    h.pg_exec(pg_conn, "SELECT 1 AS v"),
                    "25P02",
                    f"{err_cid}.in_error_25P02",
                )
                # Peer PG B and MySQL M remain healthy while pg_conn is in E
                _assert_pg_regtype_int4(
                    h,
                    h.pg_exec_ok(pg_b, "SELECT pg_typeof(NULL::int4) AS v"),
                    result_format=0,
                    stage=f"{err_cid}.peer_pg_b",
                )
                _assert_mysql_recovery(h, m, f"{err_cid}.peer_mysql_m")
                h.pg_exec_ok(pg_conn, "ROLLBACK")
                h.check(h.pg_tx_status(pg_conn) == "I", f"{err_cid}: expected tx I after ROLLBACK")
                rec_ok = _assert_pg_regtype_int4(
                    h,
                    h.pg_exec_ok(pg_conn, "SELECT pg_typeof(1::int4) AS v"),
                    result_format=0,
                    stage=f"{err_cid}.recovered",
                )

                # Argument cast error 22P02 survives pg_typeof
                h.pg_exec_ok(pg_conn, "BEGIN")
                err_22p02 = _assert_pg_error_clean(
                    h,
                    h.pg_exec(pg_conn, "SELECT pg_typeof('bad'::int4) AS v"),
                    "22P02",
                    f"{err_cid}.bad_cast_22P02",
                )
                h.check(h.pg_tx_status(pg_conn) == "E", f"{err_cid}: expected tx E after 22P02")
                h.pg_exec_ok(pg_conn, "ROLLBACK")
                h.check(
                    h.pg_tx_status(pg_conn) == "I",
                    f"{err_cid}: expected tx I after 22P02 ROLLBACK",
                )
                rec_after_22p02 = _assert_pg_regtype_int4(
                    h,
                    h.pg_exec_ok(pg_conn, "SELECT pg_typeof(NULL::int4) AS v"),
                    result_format=0,
                    stage=f"{err_cid}.recovered_after_22P02",
                )

                if pg_ref is not None:
                    h.check(
                        err_q["sqlstate"] == pg_ref["errors"]["arity_simple"]["sqlstate"]
                        and err_p["sqlstate"] == pg_ref["errors"]["arity_extended"]["sqlstate"]
                        and err_tx["sqlstate"] == pg_ref["errors"]["arity_tx"]["sqlstate"]
                        and err_25p02["sqlstate"] == pg_ref["errors"]["in_error_25p02"]["sqlstate"]
                        and err_22p02["sqlstate"] == pg_ref["errors"]["bad_cast_22p02"]["sqlstate"],
                        f"{err_cid}: PG error SQLSTATE mismatch vs PG ref",
                    )

                h.record_stage(
                    err_cid,
                    "arity_and_cast_errors_recovery",
                    "pg",
                    {
                        "simple_err": err_q,
                        "extended_stage": ext_stage,
                        "extended_err": err_p,
                        "tx_err": err_tx,
                        "in_error_25p02": err_25p02,
                        "recovered_42883": rec_ok,
                        "bad_cast_22p02": err_22p02,
                        "recovered_22p02": rec_after_22p02,
                    },
                    capability=CAPABILITY,
                )
                h.record_case(
                    err_cid,
                    {
                        "protocol_mode": mode_name,
                        "simple_sqlstate": err_q["sqlstate"],
                        "extended_stage": ext_stage,
                        "extended_sqlstate": err_p["sqlstate"],
                        "tx_sqlstate": err_tx["sqlstate"],
                        "in_error_sqlstate": err_25p02["sqlstate"],
                        "bad_cast_sqlstate": err_22p02["sqlstate"],
                        "recovered_val": rec_ok["text_val"],
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="pg",
                    local_passed=True,
                    reference_replayed=pg_ref_ok,
                    exact_reference_replayed=exact_pg,
                )
            finally:
                if h.pg_tx_status(pg_conn) in ("T", "E"):
                    h.pg_exec(pg_conn, "ROLLBACK")
                h.close_pg(pg_conn)

        # ------------------------------------------------------------------
        # 3. RawPgWire v3.0 & v3.2 verification (separate from libpq)
        # ------------------------------------------------------------------
        _run_raw_pg_wire_case(
            h,
            db_d=db_d,
            version=PROTOCOL_VERSION_30,
            ver_label="3.0",
            case_id="pg-raw-wire-3.0-regtype-and-arity",
            pg_ref=pg_ref,
            exact_pg=exact_pg,
        )
        _run_raw_pg_wire_case(
            h,
            db_d=db_d,
            version=PROTOCOL_VERSION_32,
            ver_label="3.2",
            case_id="pg-raw-wire-regtype-and-arity",
            pg_ref=pg_ref,
            exact_pg=exact_pg,
        )

        # ------------------------------------------------------------------
        # 4. MySQL name-policy rejection (1305/42000, NOT 1064) & recovery
        # ------------------------------------------------------------------
        for label, sql, param in [
            ("int_arg", "SELECT pg_typeof(1) AS v", (MYSQL_TYPE_LONG, 1)),
            ("null_arg", "SELECT pg_typeof(NULL) AS v", (MYSQL_TYPE_LONG, None)),
        ]:
            cid = f"mysql-reject-pg-typeof-{label}"
            # COM_QUERY
            m_err_q = _assert_mysql_name_policy_reject(
                h, m.query(sql), f"{cid}.com_query"
            )
            rec_q = _assert_mysql_recovery(h, m, f"{cid}.com_query_rec")

            # COM_STMT_PREPARE (literal arg)
            p_stage, m_err_p = _mysql_prepared_expect_name_policy_err(
                h, m, sql, [], f"{cid}.const_prep"
            )
            rec_p = _assert_mysql_recovery(h, m, f"{cid}.const_prep_rec")

            # COM_STMT_PREPARE/EXECUTE (parameterized ? arg)
            bp_stage, m_err_bp = _mysql_prepared_expect_name_policy_err(
                h, m, "SELECT pg_typeof(?) AS v", [param], f"{cid}.bind_prep"
            )
            rec_bp = _assert_mysql_recovery(h, m, f"{cid}.bind_prep_rec")

            # Explicit BEGIN -> reject -> ROLLBACK -> recovery + PG A/B unaffected
            h.mysql_ok(m, "BEGIN")
            m_err_tx = _assert_mysql_name_policy_reject(
                h, m.query(sql), f"{cid}.tx_query"
            )
            _assert_pg_regtype_int4(
                h,
                h.pg_exec_ok(pg_a, "SELECT pg_typeof(NULL::int4) AS v"),
                result_format=0,
                stage=f"{cid}.peer_pg_a",
            )
            _assert_pg_regtype_int4(
                h,
                h.pg_exec_ok(pg_b, "SELECT pg_typeof(1::int4) AS v"),
                result_format=0,
                stage=f"{cid}.peer_pg_b",
            )
            h.mysql_ok(m, "ROLLBACK")
            rec_tx = _assert_mysql_recovery(h, m, f"{cid}.tx_rec")
            h.check(
                h.mysql_read_ordered_rows(m, db_d, "t")["rows"] == [["1", "10"]]
                and h.mysql_read_ordered_rows(m, db_e, "t")["rows"] == [["1", "90"]],
                f"{cid}: D.t/E.t modified after MySQL reject/recovery",
            )

            my_ref_cmp = None
            if my_ref is not None:
                rc = my_ref["cases"][label]
                h.check(
                    m_err_q["error_code"] == rc["com_query"]["error_code"] == 1305
                    and m_err_q["sqlstate"] == rc["com_query"]["sqlstate"] == "42000"
                    and m_err_p["error_code"] == rc["prepared"]["error_code"] == 1305
                    and m_err_p["sqlstate"] == rc["prepared"]["sqlstate"] == "42000"
                    and m_err_bp["error_code"] == rc["bind_prepared"]["error_code"] == 1305
                    and m_err_bp["sqlstate"] == rc["bind_prepared"]["sqlstate"] == "42000"
                    and m_err_tx["error_code"] == rc["tx_query"]["error_code"] == 1305
                    and m_err_tx["sqlstate"] == rc["tx_query"]["sqlstate"] == "42000",
                    f"{cid}: MySQL error_code/sqlstate mismatch vs MySQL 8 ref",
                )
                my_ref_cmp = {
                    "compared": True,
                    "ref_version": my_ref["version"],
                    "error_code_match": True,
                    "sqlstate_match": True,
                    "local_const_prep_stage": p_stage,
                    "ref_const_prep_stage": rc["prepared_stage"],
                    "local_bind_prep_stage": bp_stage,
                    "ref_bind_prep_stage": rc["bind_prepared_stage"],
                }

            h.record_stage(
                cid,
                "mysql_name_policy_reject_and_recovery",
                "mysql",
                {
                    "sql": sql,
                    "com_query": m_err_q,
                    "com_query_recovered": rec_q,
                    "const_prepared_stage": p_stage,
                    "const_prepared": m_err_p,
                    "const_prepared_recovered": rec_p,
                    "bind_prepared_stage": bp_stage,
                    "bind_prepared": m_err_bp,
                    "bind_prepared_recovered": rec_bp,
                    "tx_query": m_err_tx,
                    "tx_recovered": rec_tx,
                    "ref_comparison": my_ref_cmp,
                },
                capability=CAPABILITY,
            )
            h.record_case(
                cid,
                {
                    "sql": sql,
                    "com_query_code": m_err_q["error_code"],
                    "com_query_sqlstate": m_err_q["sqlstate"],
                    "com_query_msg": m_err_q["message"],
                    "prepared_stage": p_stage,
                    "prepared_code": m_err_p["error_code"],
                    "prepared_sqlstate": m_err_p["sqlstate"],
                    "bind_prepared_stage": bp_stage,
                    "bind_prepared_code": m_err_bp["error_code"],
                    "not_syntax_error_1064": True,
                    "recovered_select_1": True,
                    "ref_comparison": my_ref_cmp,
                },
                category="business",
                capability=CAPABILITY,
                dialect="mysql",
                local_passed=True,
                reference_replayed=my_ref_ok,
                exact_reference_replayed=my_ref_ok,
            )

        # ------------------------------------------------------------------
        # 5. Bidirectional cross-entry interleaving: PG->MySQL->PG & MySQL->PG->MySQL
        #    mixing constants and prepared rebind across PG A, PG B, and MySQL M
        # ------------------------------------------------------------------
        inter_stmt_a = "typeof_interleave_a"
        inter_stmt_b = "typeof_interleave_b"
        h.check(
            h.pg_prepare(
                pg_a, inter_stmt_a, "SELECT pg_typeof($1::int4) AS v", [OID_INT4]
            )["status"]
            == PGRES_COMMAND_OK,
            "interleave prepare on pg_a failed",
        )
        h.check(
            h.pg_prepare(
                pg_b, inter_stmt_b, "SELECT pg_typeof($1::int4) AS v", [OID_INT4]
            )["status"]
            == PGRES_COMMAND_OK,
            "interleave prepare on pg_b failed",
        )
        for rnd in range(2):
            cid = f"interleave-round-{rnd + 1}"
            # Direction 1: PG (rebind NULL binary) -> MySQL (COM_QUERY + prepared reject & recover) -> PG (rebind 1 text + peer B)
            p1 = _assert_pg_regtype_int4(
                h,
                h.pg_exec_prepared(pg_a, inter_stmt_a, [None], [0], result_format=1),
                result_format=1,
                stage=f"{cid}.p_m_p.pg_a_null_bin",
            )
            m_rej1 = _assert_mysql_name_policy_reject(
                h, m.query("SELECT pg_typeof(1) AS v"), f"{cid}.p_m_p.mysql_q"
            )
            m_p_stage1, m_prej1 = _mysql_prepared_expect_name_policy_err(
                h, m, "SELECT pg_typeof(NULL) AS v", [], f"{cid}.p_m_p.mysql_prep"
            )
            _assert_mysql_recovery(h, m, f"{cid}.p_m_p.mysql_rec")
            p2 = _assert_pg_regtype_int4(
                h,
                h.pg_exec_prepared(pg_a, inter_stmt_a, ["1"], [0], result_format=0),
                result_format=0,
                stage=f"{cid}.p_m_p.pg_a_int_txt",
            )
            p_b_check = _assert_pg_regtype_int4(
                h,
                h.pg_exec_prepared(
                    pg_b, inter_stmt_b, [None], [1], result_format=1
                ),
                result_format=1,
                stage=f"{cid}.p_m_p.pg_b_null_bin",
            )

            # Direction 2: MySQL (NULL reject) -> PG (constant pg_catalog + rebind 2 binary) -> MySQL (recover & table read)
            m_rej2 = _assert_mysql_name_policy_reject(
                h, m.query("SELECT pg_typeof(NULL) AS v"), f"{cid}.m_p_m.mysql_null"
            )
            p3 = _assert_pg_regtype_int4(
                h,
                h.pg_exec_ok(pg_a, "SELECT pg_catalog.pg_typeof(NULL::int4) AS v"),
                result_format=0,
                stage=f"{cid}.m_p_m.pg_a_qual_null",
            )
            p4 = _assert_pg_regtype_int4(
                h,
                h.pg_exec_prepared(
                    pg_b,
                    inter_stmt_b,
                    [(2).to_bytes(4, "big", signed=True)],
                    [1],
                    result_format=1,
                ),
                result_format=1,
                stage=f"{cid}.m_p_m.pg_b_2_bin",
            )
            m_rec2 = _assert_mysql_recovery(h, m, f"{cid}.m_p_m.mysql_rec")
            h.check(
                h.pg_read_ordered_rows(pg_a, "public.t")["rows_text"] == [["1", "10"]]
                and h.mysql_read_ordered_rows(m, db_d, "t")["rows"] == [["1", "10"]]
                and h.mysql_read_ordered_rows(m, db_e, "t")["rows"] == [["1", "90"]],
                f"{cid}: table snapshot mismatch during interleaving",
            )

            h.record_stage(
                cid,
                "bidirectional_interleave",
                "dual",
                {
                    "p_m_p": {
                        "pg_a_null_bin": p1,
                        "mysql_q_reject": m_rej1,
                        "mysql_prep_stage": m_p_stage1,
                        "mysql_prep_reject": m_prej1,
                        "pg_a_int_txt": p2,
                        "pg_b_null_bin": p_b_check,
                    },
                    "m_p_m": {
                        "mysql_null_reject": m_rej2,
                        "pg_a_qual_null": p3,
                        "pg_b_2_bin": p4,
                        "mysql_recovered": m_rec2,
                    },
                },
                capability=CAPABILITY,
            )
            h.record_case(
                cid,
                {
                    "pg_bin_hex": p1["raw_hex"],
                    "pg_text": p2["text_val"],
                    "pg_b_bin_hex": p_b_check["raw_hex"],
                    "mysql_reject_code": m_rej1["error_code"],
                    "mysql_null_reject_code": m_rej2["error_code"],
                    "mysql_recovered": True,
                },
                category="business",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=True,
                reference_replayed=(pg_ref_ok and my_ref_ok),
                exact_reference_replayed=(exact_pg and my_ref_ok),
            )

        # ------------------------------------------------------------------
        # 6. Pre-close snapshot & independent-connection post-run cleanup verify
        # ------------------------------------------------------------------
        snap_after = _full_snapshot(h, pg_a, pg_b, m, "snapshot_after")
        h.check(snap_after == snap_before, f"snapshot drift: before={snap_before} after={snap_after}")
        h.check(h.pg_tx_status(pg_a) == "I" and h.pg_tx_status(pg_b) == "I", "PG A/B tx must be I")
        h.check(m.ping()["ok"], "MySQL M ping failed")

        # Close working connections and verify cleanly from brand-new independent connections
        h.close_pg(pg_a)
        h.close_pg(pg_b)
        h.close_mysql(m)

        pg_verify = h.open_pg(db_d)
        m_verify = h.open_mysql(db_d)
        try:
            v_pg_ctx = h.capture_pg_session_context(pg_verify)
            v_my_ctx = h.capture_mysql_session_context(m_verify)
            h.check(
                v_pg_ctx["current_database"] == db_d
                and v_pg_ctx["current_schema"] == "public"
                and v_pg_ctx["tx_status"] == "I",
                f"independent PG verify context mismatch: {v_pg_ctx}",
            )
            v_typeof = _assert_pg_regtype_int4(
                h,
                h.pg_exec_ok(pg_verify, "SELECT pg_typeof(NULL::int4) AS v"),
                result_format=0,
                stage="cleanup_verify.pg_typeof",
            )
            v_pg_t = h.pg_read_ordered_rows(pg_verify, "public.t")
            v_my_d = h.mysql_read_ordered_rows(m_verify, db_d, "t")
            v_my_e = h.mysql_read_ordered_rows(m_verify, db_e, "t")
            h.check(v_pg_t["rows_text"] == [["1", "10"]], f"verify PG public.t: {v_pg_t}")
            h.check(v_my_d["rows"] == [["1", "10"]], f"verify MySQL D.t: {v_my_d}")
            h.check(v_my_e["rows"] == [["1", "90"]], f"verify MySQL E.t: {v_my_e}")
            v_pg_shadow = _check_no_shadow_objects_pg(h, pg_verify, "cleanup_verify.pg_shadow")
            v_my_shadow = _check_no_shadow_objects_mysql(h, m_verify, "cleanup_verify.my_shadow")
            v_my_rej = _assert_mysql_name_policy_reject(
                h, m_verify.query("SELECT pg_typeof(1) AS v"), "cleanup_verify.my_reject"
            )
            _assert_mysql_recovery(h, m_verify, "cleanup_verify.my_rec")
            h.check(m_verify.ping()["ok"], "independent MySQL verify ping failed")

            h.mark_cleanup_verified()
            h.record_case(
                "cleanup-and-snapshot-after",
                {
                    "snapshot_after_equals_before": True,
                    "independent_pg_context": v_pg_ctx,
                    "independent_mysql_context": v_my_ctx,
                    "independent_pg_typeof": v_typeof,
                    "independent_mysql_reject": v_my_rej,
                    "shadow_pg": v_pg_shadow,
                    "shadow_mysql": v_my_shadow,
                    "d_t_rows": v_my_d["rows"],
                    "e_t_rows": v_my_e["rows"],
                },
                category="cleanup",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=True,
                reference_replayed=(pg_ref_ok and my_ref_ok),
                exact_reference_replayed=(exact_pg and my_ref_ok),
                cleanup_verified=True,
            )
        finally:
            h.close_pg(pg_verify)
            h.close_mysql(m_verify)

    print(json.dumps({"task_id": TASK_ID, "status": "ok"}))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    main()
