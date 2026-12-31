# Copyright 2026 AsterSQL.
"""Task 6 acceptance script: MySQL failed transaction does not pollute PostgreSQL.

Verifies over real dual-entry TCP listeners (system libpq + real MySQL wire):
- MySQL M starts BEGIN, updates D.t to v=13, then triggers duplicate PK INSERT (1, 99) ->
  receives MySQL-native error 1062 / SQLSTATE 23000 (never PG's 'E' / 25P02), with no
  pseudo-success frame and with uncommitted v=13 preserved inside M's active transaction.
- PG A remains in idle state ('I') at every stage (after M UPDATE, after M duplicate-PK
  error, and after M explicit ROLLBACK): reads committed v=10 via Simple, Extended
  PQexecParams (text/binary), and fresh-Bind PQprepare/PQdescribePrepared/PQexecPrepared
  (text/binary), executes SET/SHOW/current_setting/parameter_status/RESET application_name
  cleanly, and restores initial application_name.
- MySQL M explicitly executes ROLLBACK -> both M (COM_QUERY + same prepared COM_STMT) and
  PG A (Simple + Extended text/binary) observe v=10 and recover cleanly; sentinel E.t
  remains [(1, 90)].
- Covers both COM_QUERY and COM_STMT_PREPARE/EXECUTE duplicate-key paths across PG libpq
  protocol modes (default, 3.0, 3.2), raw wire Describe probes (3.0, 3.2), independent
  post-rollback & post-restore observers, and real dual-connection MySQL 8 + PG reference
  differential replay.
"""
from __future__ import annotations

from pathlib import Path
import struct
import sys
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg20_coexist_common import (  # noqa: E402
    MYSQL_TYPE_LONG,
    OID_INT4,
    PGRES_COMMAND_OK,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
    MysqlWireClient,
    build_close,
    build_describe,
    build_parse,
    mysql_col_meta,
    parse_coexist_args,
    parse_param_desc,
    parse_row_desc,
    pg_field_meta,
)

CAPABILITY = "SESSION-TXN-FAILED.mysql_failed_txn_does_not_pollute_pg"
MYSQL_SERVER_STATUS_IN_TRANS = 0x0001


def _in_trans(res: dict[str, Any]) -> bool:
    return bool(res.get("status_flags", 0) & MYSQL_SERVER_STATUS_IN_TRANS)


def _assert_pg_int4_field(
    h: CoexistHarness, obs: dict[str, Any], expected_name: str, expected_format: int
) -> dict[str, Any]:
    h.check(obs["status"] == PGRES_TUPLES_OK, f"expected PGRES_TUPLES_OK: {obs}")
    h.check(len(obs["fields"]) == 1, f"expected 1 PG field: {obs['fields']}")
    field = obs["fields"][0]
    h.check(field["name"] == expected_name, f"PG field name mismatch: {field}")
    h.check(field["oid"] == OID_INT4, f"PG field oid mismatch: {field}")
    h.check(field["size"] == 4, f"PG field size mismatch: {field}")
    h.check(field["format"] == expected_format, f"PG field format mismatch: {field}")
    return pg_field_meta(obs)[0]


def _assert_mysql_int_col(
    h: CoexistHarness, res: dict[str, Any], expected_name: str
) -> dict[str, Any]:
    h.check(bool(res["ok"]), f"MySQL query failed: {res}")
    h.check(res["warnings"] == 0, f"unexpected MySQL warnings: {res}")
    h.check(len(res["columns"]) == 1, f"expected 1 MySQL column: {res['columns']}")
    col = res["columns"][0]
    h.check(col["name"] == expected_name, f"MySQL col name mismatch: {col}")
    h.check(col["type_code"] == MYSQL_TYPE_LONG, f"MySQL col type_code mismatch: {col}")
    h.check(col["charset"] == 63, f"MySQL col charset mismatch: {col}")
    h.check(col["decimals"] == 0, f"MySQL col decimals mismatch: {col}")
    h.check(col["length"] > 0, f"MySQL col length mismatch: {col}")
    return mysql_col_meta(res)[0]


def _read_pg_v_simple(
    h: CoexistHarness, pg: Any, table: str = "public.t"
) -> tuple[int, dict[str, Any]]:
    h.check(h.pg_tx_status(pg) == "I", f"PG pre-simple tx_status: {h.pg_tx_status(pg)}")
    sql = f"SELECT v FROM {table} WHERE id = 1"
    obs = h.pg_exec_ok(pg, sql)
    meta = _assert_pg_int4_field(h, obs, "v", 0)
    h.check(
        len(obs["rows_text"]) == 1 and len(obs["rows_text"][0]) == 1,
        f"PG simple rows: {obs}",
    )
    val = int(obs["rows_text"][0][0])
    h.check(h.pg_tx_status(pg) == "I", f"PG post-simple tx_status: {h.pg_tx_status(pg)}")
    return val, {
        "sql": sql,
        "value": val,
        "row_count": len(obs["rows_text"]),
        "col_count": len(obs["fields"]),
        "command": obs["command"],
        "cmd_tuples": obs["cmd_tuples"],
        "raw_hex": obs["rows"][0][0],
        "field_meta": meta,
        "tx_status": h.pg_tx_status(pg),
    }


def _read_pg_v_params(
    h: CoexistHarness, pg: Any, result_format: int, table: str = "public.t"
) -> tuple[int, dict[str, Any]]:
    h.check(h.pg_tx_status(pg) == "I", f"PG pre-params tx_status: {h.pg_tx_status(pg)}")
    sql = f"SELECT v FROM {table} WHERE id = $1::int4"
    pvals: list[str | bytes | None] = ["1"] if result_format == 0 else [struct.pack("!i", 1)]
    pfmts = [0] if result_format == 0 else [1]
    obs = h.pg_exec_params(
        pg,
        sql,
        param_types=[OID_INT4],
        param_values=pvals,
        param_formats=pfmts,
        result_format=result_format,
    )
    meta = _assert_pg_int4_field(h, obs, "v", result_format)
    h.check(len(obs["rows"]) == 1 and len(obs["rows"][0]) == 1, f"PG param rows: {obs}")
    if result_format == 0:
        val = int(obs["rows_text"][0][0])
    else:
        raw = bytes.fromhex(obs["rows"][0][0])
        h.check(len(raw) == 4, f"PG binary int4 len: {raw!r}")
        (val,) = struct.unpack("!i", raw)
    h.check(h.pg_tx_status(pg) == "I", f"PG post-params tx_status: {h.pg_tx_status(pg)}")
    return val, {
        "sql": sql,
        "param_oid": OID_INT4,
        "param_format": pfmts[0],
        "result_format": result_format,
        "value": val,
        "raw_hex": obs["rows"][0][0],
        "row_count": len(obs["rows"]),
        "col_count": len(obs["fields"]),
        "command": obs["command"],
        "cmd_tuples": obs["cmd_tuples"],
        "field_meta": meta,
        "tx_status": h.pg_tx_status(pg),
    }


def _read_pg_v_prepared(
    h: CoexistHarness,
    pg: Any,
    stmt_name: str,
    desc_field: dict[str, Any],
    result_format: int,
) -> tuple[int, dict[str, Any]]:
    h.check(h.pg_tx_status(pg) == "I", f"PG pre-prepared tx_status: {h.pg_tx_status(pg)}")
    pvals: list[str | bytes | None] = ["1"] if result_format == 0 else [struct.pack("!i", 1)]
    pfmts = [0] if result_format == 0 else [1]
    obs = h.pg_exec_prepared(
        pg,
        stmt_name,
        param_values=pvals,
        param_formats=pfmts,
        result_format=result_format,
    )
    meta = _assert_pg_int4_field(h, obs, "v", result_format)
    for k in ("name", "oid", "size", "mod", "table", "attribute"):
        h.check(
            meta[k] == desc_field[k],
            f"PG prepared meta {k} mismatch: exec={meta} desc={desc_field}",
        )
    h.check(len(obs["rows"]) == 1 and len(obs["rows"][0]) == 1, f"PG prepared rows: {obs}")
    if result_format == 0:
        val = int(obs["rows_text"][0][0])
    else:
        raw = bytes.fromhex(obs["rows"][0][0])
        h.check(len(raw) == 4, f"PG prepared binary int4 len: {raw!r}")
        (val,) = struct.unpack("!i", raw)
    h.check(h.pg_tx_status(pg) == "I", f"PG post-prepared tx_status: {h.pg_tx_status(pg)}")
    return val, {
        "stmt_name": stmt_name,
        "param_format": pfmts[0],
        "result_format": result_format,
        "value": val,
        "raw_hex": obs["rows"][0][0],
        "row_count": len(obs["rows"]),
        "col_count": len(obs["fields"]),
        "command": obs["command"],
        "cmd_tuples": obs["cmd_tuples"],
        "field_meta": meta,
        "tx_status": h.pg_tx_status(pg),
    }


def _pg_exercise_application_name(
    h: CoexistHarness,
    pg: Any,
    target_app_name: str,
    initial_app_name: str,
) -> dict[str, Any]:
    """SET, read back (SHOW + current_setting + PQparameterStatus), RESET, and verify restore."""
    h.check(h.pg_tx_status(pg) == "I", f"PG pre-SET tx_status: {h.pg_tx_status(pg)}")
    set_obs = h.pg_exec_ok(pg, f"SET application_name = '{target_app_name}'")
    h.check(set_obs["status"] == PGRES_COMMAND_OK, f"PG SET application_name: {set_obs}")
    h.check(set_obs["command"] == "SET", f"PG SET command tag: {set_obs}")
    h.check(h.pg_tx_status(pg) == "I", f"PG post-SET tx_status: {h.pg_tx_status(pg)}")

    show_set = h.pg_exec_ok(pg, "SHOW application_name")
    curr_set = h.pg_exec_ok(pg, "SELECT current_setting('application_name')")
    param_set = h.pq.parameter_status(pg, "application_name")
    h.check(show_set["rows_text"] == [[target_app_name]], f"PG SHOW after SET: {show_set}")
    h.check(
        curr_set["rows_text"] == [[target_app_name]],
        f"PG current_setting after SET: {curr_set}",
    )
    h.check(
        param_set == target_app_name,
        f"PG parameter_status after SET: got={param_set!r} expected={target_app_name!r}",
    )
    h.check(h.pg_tx_status(pg) == "I", f"PG post-SHOW tx_status: {h.pg_tx_status(pg)}")

    reset_obs = h.pg_exec_ok(pg, "RESET application_name")
    h.check(reset_obs["status"] == PGRES_COMMAND_OK, f"PG RESET application_name: {reset_obs}")
    h.check(reset_obs["command"] == "RESET", f"PG RESET command tag: {reset_obs}")
    h.check(h.pg_tx_status(pg) == "I", f"PG post-RESET tx_status: {h.pg_tx_status(pg)}")

    show_reset = h.pg_exec_ok(pg, "SHOW application_name")
    curr_reset = h.pg_exec_ok(pg, "SELECT current_setting('application_name')")
    param_reset = h.pq.parameter_status(pg, "application_name")
    h.check(
        show_reset["rows_text"] == [[initial_app_name]],
        f"PG SHOW after RESET: got={show_reset} expected={initial_app_name!r}",
    )
    h.check(
        curr_reset["rows_text"] == [[initial_app_name]],
        f"PG current_setting after RESET: got={curr_reset} expected={initial_app_name!r}",
    )
    h.check(
        param_reset == initial_app_name,
        f"PG parameter_status after RESET: got={param_reset!r} expected={initial_app_name!r}",
    )
    h.check(h.pg_tx_status(pg) == "I", f"PG post-RESET-verify tx_status: {h.pg_tx_status(pg)}")

    return {
        "target_application_name": target_app_name,
        "initial_application_name": initial_app_name,
        "set_command": set_obs["command"],
        "show_after_set": show_set["rows_text"][0][0],
        "current_setting_after_set": curr_set["rows_text"][0][0],
        "parameter_status_after_set": param_set,
        "reset_command": reset_obs["command"],
        "show_after_reset": show_reset["rows_text"][0][0],
        "current_setting_after_reset": curr_reset["rows_text"][0][0],
        "parameter_status_after_reset": param_reset,
        "tx_status": h.pg_tx_status(pg),
    }


def _pg_observe_stage(
    h: CoexistHarness,
    pg: Any,
    stmt_name: str,
    desc_field: dict[str, Any],
    expected_v: int,
    target_app_name: str,
    initial_app_name: str,
    table: str = "public.t",
) -> dict[str, Any]:
    """Run full PG observer checks (Simple, Params text/binary, Prepared text/binary, ordered,
    and SET/SHOW/current_setting/RESET application_name) asserting idle 'I' throughout."""
    h.check(h.pg_tx_status(pg) == "I", f"PG stage start tx_status: {h.pg_tx_status(pg)}")
    exp_bin_hex = struct.pack("!i", expected_v).hex()

    s_val, s_obs = _read_pg_v_simple(h, pg, table)
    t_val, t_obs = _read_pg_v_params(h, pg, 0, table)
    b_val, b_obs = _read_pg_v_params(h, pg, 1, table)
    pt_val, pt_obs = _read_pg_v_prepared(h, pg, stmt_name, desc_field, 0)
    pb_val, pb_obs = _read_pg_v_prepared(h, pg, stmt_name, desc_field, 1)
    ordered = h.pg_read_ordered_rows(pg, table)

    h.check(s_val == expected_v, f"PG simple value mismatch: expected={expected_v} obs={s_obs}")
    h.check(t_val == expected_v, f"PG params text mismatch: expected={expected_v} obs={t_obs}")
    h.check(
        b_val == expected_v and b_obs["raw_hex"] == exp_bin_hex,
        f"PG params binary mismatch: expected={expected_v} obs={b_obs}",
    )
    h.check(
        pt_val == expected_v,
        f"PG prepared text mismatch: expected={expected_v} obs={pt_obs}",
    )
    h.check(
        pb_val == expected_v and pb_obs["raw_hex"] == exp_bin_hex,
        f"PG prepared binary mismatch: expected={expected_v} obs={pb_obs}",
    )
    h.check(
        ordered["rows_text"] == [["1", str(expected_v)]],
        f"PG ordered rows mismatch: expected={expected_v} obs={ordered}",
    )

    setting = _pg_exercise_application_name(h, pg, target_app_name, initial_app_name)
    h.check(h.pg_tx_status(pg) == "I", f"PG stage end tx_status: {h.pg_tx_status(pg)}")
    return {
        "tx_status": h.pg_tx_status(pg),
        "simple": s_obs,
        "params_text": t_obs,
        "params_binary": b_obs,
        "prepared_text": pt_obs,
        "prepared_binary": pb_obs,
        "ordered": ordered,
        "application_name": setting,
    }


def _read_mysql_v(
    h: CoexistHarness, mysql: MysqlWireClient, db: str | None = None, table: str = "t"
) -> tuple[int, dict[str, Any]]:
    target_db = db or h.db_d
    sql = f"SELECT v FROM `{target_db}`.`{table}` WHERE id = 1"
    res = h.mysql_ok(mysql, sql)
    meta = _assert_mysql_int_col(h, res, "v")
    h.check(len(res["rows"]) == 1 and len(res["rows"][0]) == 1, f"MySQL rows: {res}")
    val = int(res["rows"][0][0])
    return val, {
        "sql": sql,
        "value": val,
        "row_count": len(res["rows"]),
        "col_count": len(res["columns"]),
        "warnings": res["warnings"],
        "status_flags": res["status_flags"],
        "in_trans": _in_trans(res),
        "column_meta": meta,
    }


def _read_mysql_v_stmt_once(
    h: CoexistHarness, mysql: MysqlWireClient, stmt_id: int, sql: str
) -> tuple[int, dict[str, Any]]:
    res = mysql.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
    meta = _assert_mysql_int_col(h, res, "v")
    h.check(len(res["rows"]) == 1 and len(res["rows"][0]) == 1, f"MySQL stmt rows: {res}")
    val = int(res["rows"][0][0])
    return val, {
        "sql": sql,
        "stmt_id": stmt_id,
        "param_types": [MYSQL_TYPE_LONG],
        "param_values": [1],
        "value": val,
        "rows": res["rows"],
        "row_count": len(res["rows"]),
        "col_count": len(res["columns"]),
        "warnings": res["warnings"],
        "status_flags": res["status_flags"],
        "in_trans": _in_trans(res),
        "column_meta": meta,
    }


def _read_mysql_v_prepared(
    h: CoexistHarness, mysql: MysqlWireClient, db: str | None = None, table: str = "t"
) -> tuple[int, dict[str, Any]]:
    target_db = db or h.db_d
    sql = f"SELECT v FROM `{target_db}`.`{table}` WHERE id = ?"
    prep = mysql.stmt_prepare(sql)
    h.check(
        bool(prep["ok"]) and prep["num_params"] == 1 and prep["num_columns"] == 1,
        f"MySQL stmt_prepare failed: {prep}",
    )
    try:
        val, obs = _read_mysql_v_stmt_once(h, mysql, prep["stmt_id"], sql)
        obs["param_defs"] = prep["param_defs"]
        obs["column_defs"] = prep["column_defs"]
        return val, obs
    finally:
        mysql.stmt_close(prep["stmt_id"])


def _assert_mysql_dup_pk_err(
    h: CoexistHarness, res: dict[str, Any], label: str
) -> dict[str, Any]:
    """Assert MySQL-native duplicate key error 1062 / 23000 with no pseudo-success frame."""
    h.check(not res["ok"], f"{label}: expected error, got ok={res}")
    h.check(res["error_code"] == 1062, f"{label}: expected error_code=1062, got {res}")
    h.check(res["sqlstate"] == "23000", f"{label}: expected sqlstate=23000, got {res}")
    h.check(res["sqlstate"] != "25P02", f"{label}: must not emit PG 25P02: {res}")
    h.check(bool(res["message"]), f"{label}: expected non-empty error message: {res}")
    h.check(res["rows"] == [], f"{label}: expected no result rows on error: {res}")
    h.check(res["affected_rows"] == 0, f"{label}: expected affected_rows=0 on error: {res}")
    return {
        "ok": res["ok"],
        "error_code": res["error_code"],
        "sqlstate": res["sqlstate"],
        "message": res["message"],
        "affected_rows": res["affected_rows"],
        "row_count": len(res["rows"]),
        "warnings": res["warnings"],
    }


def _verify_mapping_and_identity(
    h: CoexistHarness, pg: Any, mysql: MysqlWireClient, mode_name: str
) -> tuple[dict[str, Any], str]:
    pg_ctx = h.capture_pg_session_context(pg)
    my_ctx = h.capture_mysql_session_context(mysql)

    h.check(pg_ctx["db"] == h.db_d, f"PG db mismatch: {pg_ctx}")
    h.check(pg_ctx["current_database"] == h.db_d, f"PG current_database mismatch: {pg_ctx}")
    h.check(pg_ctx["current_schema"] == "public", f"PG current_schema mismatch: {pg_ctx}")
    h.check(pg_ctx["protocol_version"] >= 3, f"PG protocol_version: {pg_ctx}")
    h.check(pg_ctx["tx_status"] == "I", f"PG initial tx_status: {pg_ctx}")
    h.check(pg_ctx["transaction_isolation"] == "read committed", f"PG iso: {pg_ctx}")
    h.check(my_ctx["transaction_isolation"] == "READ-COMMITTED", f"MySQL iso: {my_ctx}")
    h.check(my_ctx["autocommit"] == "1", f"MySQL autocommit: {my_ctx}")

    init_app_show = h.pg_exec_ok(pg, "SHOW application_name")["rows_text"][0][0]
    init_app_curr = h.pg_exec_ok(pg, "SELECT current_setting('application_name')")["rows_text"][0][0]
    init_app_param = h.pq.parameter_status(pg, "application_name") or ""
    h.check(
        init_app_show == init_app_curr == init_app_param,
        f"PG initial application_name mismatch: show={init_app_show!r} curr={init_app_curr!r} param={init_app_param!r}",
    )

    pg_init_ordered = h.pg_read_ordered_rows(pg, "public.t")
    h.check(pg_init_ordered["rows_text"] == [["1", "10"]], f"PG init ordered: {pg_init_ordered}")
    h.check(
        [f["oid"] for f in pg_init_ordered["fields"]] == [OID_INT4, OID_INT4],
        f"PG init field OIDs: {pg_init_ordered}",
    )

    my_cat = h.mysql_ok(
        mysql,
        "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
        f"WHERE TABLE_SCHEMA IN ('{h.db_d}', '{h.db_e}') AND TABLE_NAME = 't' "
        "ORDER BY TABLE_SCHEMA",
    )
    h.check(
        my_cat["rows"] == sorted([[h.db_d, "t"], [h.db_e, "t"]]),
        f"MySQL catalog mapping mismatch: {my_cat}",
    )

    my_d_ordered = h.mysql_read_ordered_rows(mysql, h.db_d, "t")
    my_e_ordered = h.mysql_read_ordered_rows(mysql, h.db_e, "t")
    h.check(my_d_ordered["rows"] == [["1", "10"]], f"MySQL D.t init: {my_d_ordered}")
    h.check(my_e_ordered["rows"] == [["1", "90"]], f"MySQL E.t sentinel: {my_e_ordered}")

    identity = {
        "mode": mode_name,
        "server_pid": h.server_pid,
        "pg_port": h.pg_port,
        "mysql_port": h.mysql_port,
        "pg_session": pg_ctx,
        "pg_initial_application_name": init_app_show,
        "mysql_session": my_ctx,
        "pg_d_ordered_init": pg_init_ordered,
        "mysql_catalog_rows": my_cat["rows"],
        "mysql_d_ordered_init": my_d_ordered,
        "mysql_e_ordered_sentinel": my_e_ordered,
    }
    return identity, init_app_show


def _verify_independent_observers(
    h: CoexistHarness,
    expected_d: int,
    expected_e: int,
    *,
    also_mysql_prepared: bool = False,
) -> dict[str, Any]:
    """Open fresh independent PG and MySQL connections to verify rolled-back/restored rows."""
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql()
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        pg_rows = h.pg_read_ordered_rows(pg_obs, "public.t")
        pg_bin_val, pg_bin_obs = _read_pg_v_params(h, pg_obs, result_format=1)
        my_d_rows = h.mysql_read_ordered_rows(my_obs, h.db_d, "t")
        my_e_rows = h.mysql_read_ordered_rows(my_obs, h.db_e, "t")
        h.check(
            pg_rows["rows_text"] == [["1", str(expected_d)]],
            f"independent PG observer mismatch: expected {expected_d}, got {pg_rows}",
        )
        h.check(
            pg_bin_val == expected_d,
            f"independent PG binary observer mismatch: expected {expected_d}, got {pg_bin_obs}",
        )
        h.check(
            my_d_rows["rows"] == [["1", str(expected_d)]],
            f"independent MySQL D.t observer mismatch: expected {expected_d}, got {my_d_rows}",
        )
        h.check(
            my_e_rows["rows"] == [["1", str(expected_e)]],
            f"independent MySQL E.t sentinel mismatch: expected {expected_e}, got {my_e_rows}",
        )
        out: dict[str, Any] = {
            "pg_backend_pid": h.pq.backend_pid(pg_obs),
            "pg_tx_status": h.pg_tx_status(pg_obs),
            "mysql_connection_id": my_obs.connection_id,
            "pg_d_ordered": pg_rows,
            "pg_d_binary": pg_bin_obs,
            "mysql_d_ordered": my_d_rows,
            "mysql_e_ordered": my_e_rows,
        }
        if also_mysql_prepared:
            my_prep_val, my_prep_obs = _read_mysql_v_prepared(h, my_obs, h.db_d, "t")
            h.check(
                my_prep_val == expected_d,
                f"independent MySQL prepared observer mismatch: expected {expected_d}, got {my_prep_obs}",
            )
            out["mysql_d_prepared"] = my_prep_obs
        return out
    finally:
        h.close_pg(pg_obs)
        h.close_mysql(my_obs)


def _collect_wire_describe_evidence(h: CoexistHarness) -> None:
    """Capture wire-level ParameterDescription and RowDescription across PG v3.0 and v3.2."""
    for proto_ver, label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
        wire = h.open_pg_wire(dbname=h.db_d, version=proto_ver)
        try:
            wire.send_msg(
                b"P",
                build_parse(
                    "w_sel_t6",
                    "SELECT v FROM public.t WHERE id = $1::int4",
                    [OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_sel_t6"))
            wire.send_msg(b"C", build_close("S", "w_sel_t6"))
            wire.send_msg(b"S", b"")
            msgs = wire.read_until_ready()
            h.check(bool(msgs) and msgs[-1] == (b"Z", b"I"), f"wire describe Z: {msgs}")
            h.check(not any(tag == b"E" for tag, _ in msgs), f"wire describe error: {msgs}")

            param_descs = [parse_param_desc(body) for tag, body in msgs if tag == b"t"]
            row_descs = [parse_row_desc(body) for tag, body in msgs if tag == b"T"]
            h.check(param_descs == [[OID_INT4]], f"param_descs: {param_descs}")
            h.check(len(row_descs) == 1 and len(row_descs[0]) == 1, f"row_descs: {row_descs}")
            h.check(row_descs[0][0]["name"] == "v", f"row_desc name: {row_descs[0][0]}")
            h.check(row_descs[0][0]["oid"] == OID_INT4, f"row_desc oid: {row_descs[0][0]}")
            h.check(row_descs[0][0]["size"] == 4, f"row_desc size: {row_descs[0][0]}")

            h.record_case(
                f"t6_pg_wire_describe_{label}",
                {
                    "protocol": label,
                    "sel_param_oids": param_descs[0],
                    "sel_row_desc": row_descs[0],
                },
                category="probe",
                capability=CAPABILITY,
                dialect="pg",
                local_passed=True,
                cleanup_verified=True,
            )
        finally:
            h.close_pg_wire(wire)


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay PG observer read protocols (Simple, PQexecParams text/binary, PQprepare+Bind)
    plus SET/SHOW/current_setting/parameter_status/RESET application_name on real PG reference."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    ref_table = f"pg20_ref_t6_{h.server_pid}_{h.pg_port}"
    created = False
    try:
        h.pg_exec_ok(
            pg_ref,
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
        )
        iso = h.pg_exec_ok(pg_ref, "SHOW transaction_isolation")["rows_text"][0][0]
        h.check(iso == "read committed", f"PG ref isolation mismatch: {iso}")

        init_app = h.pg_exec_ok(pg_ref, "SHOW application_name")["rows_text"][0][0]
        h.pg_exec_ok(pg_ref, f"CREATE TABLE {ref_table} (id INT PRIMARY KEY, v INT)")
        created = True
        h.pg_exec_ok(pg_ref, f"INSERT INTO {ref_table} VALUES (1, 10)")

        sel_sql = f"SELECT v FROM {ref_table} WHERE id = $1::int4"
        h.check(
            h.pg_prepare(pg_ref, "ref_t6_sel", sel_sql, [OID_INT4])["status"] == PGRES_COMMAND_OK,
            "PG ref prepare sel failed",
        )
        desc_sel = h.pg_describe_prepared(pg_ref, "ref_t6_sel")
        h.check(
            desc_sel["status"] == PGRES_COMMAND_OK and len(desc_sel["fields"]) == 1,
            f"PG ref describe sel: {desc_sel}",
        )
        desc_field = pg_field_meta(desc_sel)[0]

        stage_obs = _pg_observe_stage(
            h,
            pg_ref,
            "ref_t6_sel",
            desc_field,
            expected_v=10,
            target_app_name="coexist_t6_pg_ref",
            initial_app_name=init_app,
            table=ref_table,
        )

        exact_pg = h.mark_pg_reference_replayed("mysql_failed_pg_reference_replay")
        results = {
            "table": ref_table,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": exact_pg,
            "describe_field": desc_field,
            "simple": stage_obs["simple"],
            "ordered": stage_obs["ordered"],
            "params_text": stage_obs["params_text"],
            "params_binary": stage_obs["params_binary"],
            "prepared_text": stage_obs["prepared_text"],
            "prepared_binary": stage_obs["prepared_binary"],
            "application_name": stage_obs["application_name"],
        }
        h.record_stage(
            "mysql_failed_reference",
            "pg_observer_and_setting_replay",
            "pg",
            results,
            capability=CAPABILITY,
        )
        return results, exact_pg
    finally:
        if h.pg_tx_status(pg_ref) in ("T", "E"):
            h.pg_exec(pg_ref, "ROLLBACK")
        if created:
            try:
                h.pg_exec_ok(pg_ref, f"DROP TABLE IF EXISTS {ref_table}")
                check_drop = h.pg_exec_ok(
                    pg_ref,
                    f"SELECT tablename FROM pg_tables WHERE tablename = '{ref_table}'",
                )
                if check_drop["rows_text"] != []:
                    h.cleanup_errors.append(f"pg_ref table not dropped: {ref_table}")
            except Exception as err:
                h.cleanup_errors.append(f"pg_ref cleanup failed: {err}")
        h.close_pg(pg_ref)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay MySQL COM_QUERY and COM_STMT_PREPARE/EXECUTE duplicate-key transaction error
    with a SEPARATE observer connection on real MySQL 8 to calibrate 1062/23000, in-tx
    retention of v=13 after duplicate-key error, observer visibility v=10, and ROLLBACK
    status-flag transitions."""
    my_ref_m = h.open_mysql_reference()
    if my_ref_m is None:
        return None
    my_ref_obs = h.open_mysql_reference_extra()
    h.check(my_ref_obs is not None, "MySQL reference observer connection failed")
    h.check(
        my_ref_m.connection_id != my_ref_obs.connection_id,
        f"MySQL reference connections must be distinct: {my_ref_m.connection_id}",
    )

    ref_db = f"pg20_ref_t6_{h.server_pid}_{h.mysql_port}"
    created = False
    in_tx = False
    try:
        for conn in (my_ref_m, my_ref_obs):
            h.mysql_ok(conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            h.mysql_ok(conn, "SET autocommit = 1")
            iso = h.mysql_ok(conn, "SELECT @@transaction_isolation, @@autocommit")
            h.check(iso["rows"] == [["READ-COMMITTED", "1"]], f"MySQL ref iso: {iso}")

        h.mysql_ok(my_ref_m, f"CREATE DATABASE `{ref_db}`")
        created = True
        h.mysql_ok(my_ref_m, f"CREATE TABLE `{ref_db}`.t (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref_m, f"INSERT INTO `{ref_db}`.t VALUES (1, 10)")

        # 1. Reference COM_QUERY: BEGIN -> UPDATE 13 -> INSERT (1, 99) [1062/23000] ->
        #    self-read still 13 (IN_TRANS=True), observer still 10 -> ROLLBACK -> both 10.
        q_begin = h.mysql_ok(my_ref_m, "BEGIN")
        in_tx = True
        h.check(_in_trans(q_begin) and q_begin["warnings"] == 0, f"MySQL ref q BEGIN: {q_begin}")

        q_upd = h.mysql_ok(my_ref_m, f"UPDATE `{ref_db}`.t SET v = 13 WHERE id = 1")
        h.check(
            q_upd["affected_rows"] == 1 and _in_trans(q_upd) and q_upd["warnings"] == 0,
            f"MySQL ref q UPDATE: {q_upd}",
        )
        q_before_val, q_before_obs = _read_mysql_v(h, my_ref_m, ref_db, "t")
        q_obs_before_val, q_obs_before_obs = _read_mysql_v(h, my_ref_obs, ref_db, "t")
        h.check(
            q_before_val == 13 and q_before_obs["in_trans"],
            f"MySQL ref q writer before dup err: {q_before_obs}",
        )
        h.check(
            q_obs_before_val == 10 and (not q_obs_before_obs["in_trans"]),
            f"MySQL ref q observer before dup err: {q_obs_before_obs}",
        )

        q_dup_raw = my_ref_m.query(f"INSERT INTO `{ref_db}`.t (id, v) VALUES (1, 99)")
        q_dup_err = _assert_mysql_dup_pk_err(h, q_dup_raw, "MySQL ref COM_QUERY dup PK")

        q_after_err_val, q_after_err_obs = _read_mysql_v(h, my_ref_m, ref_db, "t")
        q_after_err_ord = h.mysql_read_ordered_rows(my_ref_m, ref_db, "t")
        q_obs_after_err_val, q_obs_after_err_obs = _read_mysql_v(h, my_ref_obs, ref_db, "t")
        h.check(
            q_after_err_val == 13
            and q_after_err_obs["in_trans"]
            and q_after_err_ord["rows"] == [["1", "13"]],
            f"MySQL ref q writer after dup err must keep 13 & IN_TRANS: {q_after_err_obs}, {q_after_err_ord}",
        )
        h.check(
            q_obs_after_err_val == 10 and (not q_obs_after_err_obs["in_trans"]),
            f"MySQL ref q observer after dup err: {q_obs_after_err_obs}",
        )

        q_rb = h.mysql_ok(my_ref_m, "ROLLBACK")
        in_tx = False
        h.check((not _in_trans(q_rb)) and q_rb["warnings"] == 0, f"MySQL ref q ROLLBACK: {q_rb}")

        q_post_rb_val, q_post_rb_obs = _read_mysql_v(h, my_ref_m, ref_db, "t")
        q_obs_post_rb_val, q_obs_post_rb_obs = _read_mysql_v(h, my_ref_obs, ref_db, "t")
        h.check(
            q_post_rb_val == 10 and (not q_post_rb_obs["in_trans"]),
            f"MySQL ref q writer after rb: {q_post_rb_obs}",
        )
        h.check(
            q_obs_post_rb_val == 10 and (not q_obs_post_rb_obs["in_trans"]),
            f"MySQL ref q observer after rb: {q_obs_post_rb_obs}",
        )

        # 2. Reference COM_STMT_PREPARE / EXECUTE with separate observer + reconnect
        upd_sql = f"UPDATE `{ref_db}`.t SET v = ? WHERE id = ?"
        ins_sql = f"INSERT INTO `{ref_db}`.t (id, v) VALUES (?, ?)"
        sel_sql = f"SELECT v FROM `{ref_db}`.t WHERE id = ?"
        prep_upd = my_ref_m.stmt_prepare(upd_sql)
        prep_ins = my_ref_m.stmt_prepare(ins_sql)
        prep_sel = my_ref_m.stmt_prepare(sel_sql)
        obs_prep_sel = my_ref_obs.stmt_prepare(sel_sql)
        h.check(bool(prep_upd["ok"]) and prep_upd["num_params"] == 2, f"MySQL ref prep_upd: {prep_upd}")
        h.check(bool(prep_ins["ok"]) and prep_ins["num_params"] == 2, f"MySQL ref prep_ins: {prep_ins}")
        h.check(
            bool(prep_sel["ok"]) and prep_sel["num_params"] == 1 and prep_sel["num_columns"] == 1,
            f"MySQL ref prep_sel: {prep_sel}",
        )
        h.check(
            bool(obs_prep_sel["ok"]) and obs_prep_sel["num_params"] == 1 and obs_prep_sel["num_columns"] == 1,
            f"MySQL ref obs_prep_sel: {obs_prep_sel}",
        )
        try:
            s_begin = h.mysql_ok(my_ref_m, "BEGIN")
            in_tx = True
            h.check(_in_trans(s_begin) and s_begin["warnings"] == 0, f"MySQL ref stmt BEGIN: {s_begin}")

            s_upd = my_ref_m.stmt_execute(
                prep_upd["stmt_id"],
                [(MYSQL_TYPE_LONG, 13), (MYSQL_TYPE_LONG, 1)],
            )
            h.check(
                bool(s_upd["ok"])
                and s_upd["affected_rows"] == 1
                and _in_trans(s_upd)
                and s_upd["warnings"] == 0,
                f"MySQL ref stmt UPDATE: {s_upd}",
            )
            s_before_val, s_before_obs = _read_mysql_v_stmt_once(
                h, my_ref_m, prep_sel["stmt_id"], sel_sql
            )
            s_obs_before_val, s_obs_before_obs = _read_mysql_v_stmt_once(
                h, my_ref_obs, obs_prep_sel["stmt_id"], sel_sql
            )
            h.check(
                s_before_val == 13 and s_before_obs["in_trans"],
                f"MySQL ref stmt writer before dup err: {s_before_obs}",
            )
            h.check(
                s_obs_before_val == 10 and (not s_obs_before_obs["in_trans"]),
                f"MySQL ref stmt observer before dup err: {s_obs_before_obs}",
            )

            s_dup_raw = my_ref_m.stmt_execute(
                prep_ins["stmt_id"],
                [(MYSQL_TYPE_LONG, 1), (MYSQL_TYPE_LONG, 99)],
            )
            s_dup_err = _assert_mysql_dup_pk_err(h, s_dup_raw, "MySQL ref COM_STMT dup PK")

            s_after_err_val, s_after_err_obs = _read_mysql_v_stmt_once(
                h, my_ref_m, prep_sel["stmt_id"], sel_sql
            )
            s_obs_after_err_val, s_obs_after_err_obs = _read_mysql_v_stmt_once(
                h, my_ref_obs, obs_prep_sel["stmt_id"], sel_sql
            )
            h.check(
                s_after_err_val == 13 and s_after_err_obs["in_trans"],
                f"MySQL ref stmt writer after dup err must keep 13 & IN_TRANS: {s_after_err_obs}",
            )
            h.check(
                s_obs_after_err_val == 10 and (not s_obs_after_err_obs["in_trans"]),
                f"MySQL ref stmt observer after dup err: {s_obs_after_err_obs}",
            )

            s_rb = h.mysql_ok(my_ref_m, "ROLLBACK")
            in_tx = False
            h.check((not _in_trans(s_rb)) and s_rb["warnings"] == 0, f"MySQL ref stmt ROLLBACK: {s_rb}")

            # Re-execute the SAME prepared SELECT statement after ROLLBACK
            s_post_rb_val, s_post_rb_obs = _read_mysql_v_stmt_once(
                h, my_ref_m, prep_sel["stmt_id"], sel_sql
            )
            s_obs_post_rb_val, s_obs_post_rb_obs = _read_mysql_v_stmt_once(
                h, my_ref_obs, obs_prep_sel["stmt_id"], sel_sql
            )
            h.check(
                s_post_rb_val == 10 and (not s_post_rb_obs["in_trans"]),
                f"MySQL ref stmt writer after rb: {s_post_rb_obs}",
            )
            h.check(
                s_obs_post_rb_val == 10 and (not s_obs_post_rb_obs["in_trans"]),
                f"MySQL ref stmt observer after rb: {s_obs_post_rb_obs}",
            )
        finally:
            if in_tx:
                my_ref_m.query("ROLLBACK")
                in_tx = False
            my_ref_m.stmt_close(prep_upd["stmt_id"])
            my_ref_m.stmt_close(prep_ins["stmt_id"])
            my_ref_m.stmt_close(prep_sel["stmt_id"])
            my_ref_obs.stmt_close(obs_prep_sel["stmt_id"])

        h.check(bool(my_ref_m.ping()["ok"]), "MySQL ref ping after stmt_close")

        my_ref_reconn = h.open_mysql_reference_extra()
        h.check(my_ref_reconn is not None, "MySQL ref reconnect failed")
        try:
            h.mysql_ok(my_ref_reconn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            reconn_ord = h.mysql_read_ordered_rows(my_ref_reconn, ref_db, "t")
            h.check(reconn_ord["rows"] == [["1", "10"]], f"MySQL ref reconnect rows: {reconn_ord}")
        finally:
            h.close_mysql(my_ref_reconn)

        h.mark_mysql_reference_replayed("mysql_failed_mysql_reference_replay")
        results = {
            "database": ref_db,
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "writer_connection_id": my_ref_m.connection_id,
            "observer_connection_id": my_ref_obs.connection_id,
            "com_query": {
                "begin_status_flags": q_begin["status_flags"],
                "begin_in_trans": _in_trans(q_begin),
                "update_affected_rows": q_upd["affected_rows"],
                "update_status_flags": q_upd["status_flags"],
                "update_in_trans": _in_trans(q_upd),
                "writer_before_err": q_before_obs,
                "observer_before_err": q_obs_before_obs,
                "dup_error": q_dup_err,
                "writer_after_err": q_after_err_obs,
                "writer_after_err_ordered": q_after_err_ord,
                "observer_after_err": q_obs_after_err_obs,
                "rollback_status_flags": q_rb["status_flags"],
                "rollback_in_trans": _in_trans(q_rb),
                "writer_after_rollback": q_post_rb_obs,
                "observer_after_rollback": q_obs_post_rb_obs,
            },
            "com_stmt": {
                "upd_stmt_id": prep_upd["stmt_id"],
                "ins_stmt_id": prep_ins["stmt_id"],
                "sel_stmt_id": prep_sel["stmt_id"],
                "begin_status_flags": s_begin["status_flags"],
                "begin_in_trans": _in_trans(s_begin),
                "update_affected_rows": s_upd["affected_rows"],
                "update_status_flags": s_upd["status_flags"],
                "update_in_trans": _in_trans(s_upd),
                "writer_before_err": s_before_obs,
                "observer_before_err": s_obs_before_obs,
                "dup_error": s_dup_err,
                "writer_after_err": s_after_err_obs,
                "observer_after_err": s_obs_after_err_obs,
                "rollback_status_flags": s_rb["status_flags"],
                "rollback_in_trans": _in_trans(s_rb),
                "writer_after_rollback_same_stmt": s_post_rb_obs,
                "observer_after_rollback": s_obs_post_rb_obs,
                "reconnect_ordered": reconn_ord,
            },
        }
        h.record_stage(
            "mysql_failed_reference",
            "mysql_dual_conn_failed_txn_replay",
            "mysql",
            results,
            capability=CAPABILITY,
        )
        return results
    finally:
        if in_tx:
            my_ref_m.query("ROLLBACK")
        if created:
            try:
                h.mysql_ok(my_ref_m, f"DROP DATABASE IF EXISTS `{ref_db}`")
                chk = h.mysql_ok(
                    my_ref_m,
                    "SELECT SCHEMA_NAME FROM information_schema.schemata "
                    f"WHERE SCHEMA_NAME = '{ref_db}'",
                )
                if chk["rows"]:
                    h.cleanup_errors.append(f"mysql_ref db still exists: {ref_db}")
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref cleanup failed: {err}")
        h.close_mysql(my_ref_obs)
        h.close_mysql(my_ref_m)


def _compare_with_references(
    h: CoexistHarness,
    path_key: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    local_my_state: dict[str, Any],
    local_my_col: dict[str, Any],
    local_pg_stage: dict[str, Any],
) -> dict[str, Any]:
    diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
    if my_ref is not None and path_key in my_ref:
        ref_m = my_ref[path_key]
        h.check(
            local_my_state["begin_in_trans"] == ref_m["begin_in_trans"],
            f"MySQL {path_key} BEGIN in_trans diff: local={local_my_state} ref={ref_m}",
        )
        h.check(
            local_my_state["update_affected_rows"] == ref_m["update_affected_rows"],
            f"MySQL {path_key} UPDATE affected_rows diff: local={local_my_state} ref={ref_m}",
        )
        h.check(
            local_my_state["update_in_trans"] == ref_m["update_in_trans"],
            f"MySQL {path_key} UPDATE in_trans diff: local={local_my_state} ref={ref_m}",
        )
        h.check(
            local_my_state["writer_before_err_val"] == ref_m["writer_before_err"]["value"]
            and local_my_state["writer_before_err_in_trans"]
            == ref_m["writer_before_err"]["in_trans"],
            f"MySQL {path_key} writer_before_err diff: local={local_my_state}",
        )
        h.check(
            local_my_state["dup_error_code"] == ref_m["dup_error"]["error_code"]
            and local_my_state["dup_sqlstate"] == ref_m["dup_error"]["sqlstate"],
            f"MySQL {path_key} dup_error diff: local={local_my_state} ref={ref_m['dup_error']}",
        )
        h.check(
            local_my_state["writer_after_err_val"] == ref_m["writer_after_err"]["value"]
            and local_my_state["writer_after_err_in_trans"]
            == ref_m["writer_after_err"]["in_trans"],
            f"MySQL {path_key} writer_after_err diff: local={local_my_state}",
        )
        h.check(
            local_my_state["rollback_in_trans"] == ref_m["rollback_in_trans"],
            f"MySQL {path_key} ROLLBACK in_trans diff: local={local_my_state}",
        )
        ref_after = (
            ref_m["writer_after_rollback"]
            if path_key == "com_query"
            else ref_m["writer_after_rollback_same_stmt"]
        )
        h.check(
            local_my_state["writer_after_rb_val"] == ref_after["value"]
            and local_my_state["writer_after_rb_in_trans"] == ref_after["in_trans"],
            f"MySQL {path_key} writer_after_rb diff: local={local_my_state}",
        )
        ref_col = ref_after["column_meta"]
        for k in ("name", "type_code", "charset", "decimals"):
            h.check(
                local_my_col[k] == ref_col[k],
                f"MySQL {path_key} col {k} diff: local={local_my_col} ref={ref_col}",
            )
        diff["mysql"] = {
            "compared": True,
            "version": my_ref["version"],
            "core_match": True,
            "error_code_and_sqlstate_match": True,
            "post_error_in_tx_retention_match": True,
            "tx_status_transition_match": True,
            "metadata_deltas": {
                k: {"local": local_my_col[k], "ref": ref_col[k]}
                for k in ("length", "flags")
                if local_my_col[k] != ref_col[k]
            },
        }

    if pg_ref is not None:
        pg_deltas: dict[str, Any] = {}
        for label in ("simple", "params_binary", "prepared_binary"):
            loc_obs = local_pg_stage[label]
            ref_obs = pg_ref[label]
            h.check(
                loc_obs["value"] == ref_obs["value"],
                f"PG {label} value diff: local={loc_obs} ref={ref_obs}",
            )
            h.check(
                loc_obs["raw_hex"] == ref_obs["raw_hex"],
                f"PG {label} raw_hex diff: local={loc_obs} ref={ref_obs}",
            )
            h.check(
                loc_obs["command"] == ref_obs["command"]
                and loc_obs["cmd_tuples"] == ref_obs["cmd_tuples"],
                f"PG {label} command diff: local={loc_obs} ref={ref_obs}",
            )
            lf = loc_obs["field_meta"]
            rf = ref_obs["field_meta"]
            for k in ("name", "oid", "size", "format"):
                h.check(
                    lf[k] == rf[k],
                    f"PG {label} field {k} diff: local={lf} ref={rf}",
                )
            d = {
                k: {"local": lf[k], "ref": rf[k]}
                for k in ("mod", "table", "attribute")
                if lf[k] != rf[k]
            }
            if d:
                pg_deltas[label] = d

        loc_app = local_pg_stage["application_name"]
        ref_app = pg_ref["application_name"]
        h.check(
            loc_app["set_command"] == ref_app["set_command"]
            and loc_app["reset_command"] == ref_app["reset_command"]
            and loc_app["tx_status"] == ref_app["tx_status"] == "I",
            f"PG application_name SET/RESET contract diff: local={loc_app} ref={ref_app}",
        )
        diff["pg"] = {
            "compared": True,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": h.reference_info.get("pg", {}).get("server_version_num")
            == "180006",
            "core_match": True,
            "application_name_contract_match": True,
            "metadata_deltas": pg_deltas,
        }
    return diff


def _run_com_query_dup_pk_case(
    h: CoexistHarness,
    mode_name: str,
    pg_a: Any,
    my_m: MysqlWireClient,
    identity: dict[str, Any],
    pg_sel_stmt: str,
    pg_desc_field: dict[str, Any],
    initial_app_name: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    mode_slug = mode_name.replace(".", "_")
    cid = f"t6_com_query_dup_pk_{mode_name}"
    m_in_tx = False
    try:
        h.record_stage(cid, "init_and_mapping", "dual", identity, capability=CAPABILITY)

        # Stage 1: M BEGIN + UPDATE v=13; M sees 13; PG A sees 10 & SET/RESET application_name in I.
        begin_res = h.mysql_ok(my_m, "BEGIN")
        m_in_tx = True
        h.check(
            _in_trans(begin_res) and begin_res["warnings"] == 0,
            f"COM_QUERY BEGIN status: {begin_res}",
        )
        upd_res = h.mysql_ok(my_m, f"UPDATE `{h.db_d}`.`t` SET v = 13 WHERE id = 1")
        h.check(
            upd_res["affected_rows"] == 1 and _in_trans(upd_res) and upd_res["warnings"] == 0,
            f"COM_QUERY UPDATE: {upd_res}",
        )
        m_before_err_val, m_before_err_obs = _read_mysql_v(h, my_m, h.db_d, "t")
        m_before_err_ord = h.mysql_read_ordered_rows(my_m, h.db_d, "t")
        h.check(
            m_before_err_val == 13 and m_before_err_obs["in_trans"],
            f"COM_QUERY M self-read before err: {m_before_err_obs}",
        )
        h.check(
            m_before_err_ord["rows"] == [["1", "13"]],
            f"COM_QUERY M ordered before err: {m_before_err_ord}",
        )

        pg_after_upd = _pg_observe_stage(
            h,
            pg_a,
            pg_sel_stmt,
            pg_desc_field,
            expected_v=10,
            target_app_name=f"coexist_t6_q_upd_{mode_slug}",
            initial_app_name=initial_app_name,
        )
        h.record_stage(
            cid,
            "begin_and_update",
            "dual",
            {
                "begin_status_flags": begin_res["status_flags"],
                "begin_in_trans": _in_trans(begin_res),
                "update_affected_rows": upd_res["affected_rows"],
                "update_status_flags": upd_res["status_flags"],
                "update_in_trans": _in_trans(upd_res),
                "mysql_self_read_before_err": m_before_err_obs,
                "mysql_ordered_before_err": m_before_err_ord,
                "pg_observe_after_update": pg_after_upd,
            },
            capability=CAPABILITY,
        )

        # Stage 2: M triggers duplicate PK INSERT (1, 99) -> 1062 / 23000 (never 25P02).
        # M keeps active tx and still sees 13; PG A stays idle 'I', reads 10, sets/resets app_name.
        dup_raw = my_m.query(f"INSERT INTO `{h.db_d}`.`t` (id, v) VALUES (1, 99)")
        dup_err = _assert_mysql_dup_pk_err(h, dup_raw, f"COM_QUERY dup PK ({mode_name})")

        m_after_err_val, m_after_err_obs = _read_mysql_v(h, my_m, h.db_d, "t")
        m_after_err_ord = h.mysql_read_ordered_rows(my_m, h.db_d, "t")
        h.check(
            m_after_err_val == 13 and m_after_err_obs["in_trans"],
            f"COM_QUERY M self-read after err must keep 13 & IN_TRANS: {m_after_err_obs}",
        )
        h.check(
            m_after_err_ord["rows"] == [["1", "13"]],
            f"COM_QUERY M ordered after err: {m_after_err_ord}",
        )

        pg_during_err = _pg_observe_stage(
            h,
            pg_a,
            pg_sel_stmt,
            pg_desc_field,
            expected_v=10,
            target_app_name=f"coexist_t6_q_err_{mode_slug}",
            initial_app_name=initial_app_name,
        )
        h.record_stage(
            cid,
            "dup_pk_error_and_pg_unpolluted",
            "dual",
            {
                "mysql_dup_error": dup_err,
                "mysql_self_read_after_err": m_after_err_obs,
                "mysql_ordered_after_err": m_after_err_ord,
                "pg_during_mysql_err": pg_during_err,
            },
            capability=CAPABILITY,
        )

        # Stage 3: M explicit ROLLBACK -> IN_TRANS cleared; M & PG A read 10 and recover cleanly.
        rb_res = h.mysql_ok(my_m, "ROLLBACK")
        m_in_tx = False
        h.check(
            (not _in_trans(rb_res)) and rb_res["warnings"] == 0,
            f"COM_QUERY ROLLBACK status: {rb_res}",
        )

        m_after_plain_val, m_after_plain_obs = _read_mysql_v(h, my_m, h.db_d, "t")
        m_after_prep_val, m_after_prep_obs = _read_mysql_v_prepared(h, my_m, h.db_d, "t")
        m_after_ord = h.mysql_read_ordered_rows(my_m, h.db_d, "t")
        sentinel_ord = h.mysql_read_ordered_rows(my_m, h.db_e, "t")
        h.check(
            m_after_plain_val == 10 and (not m_after_plain_obs["in_trans"]),
            f"COM_QUERY M plain after rb: {m_after_plain_obs}",
        )
        h.check(
            m_after_prep_val == 10 and (not m_after_prep_obs["in_trans"]),
            f"COM_QUERY M prepared after rb: {m_after_prep_obs}",
        )
        h.check(m_after_ord["rows"] == [["1", "10"]], f"COM_QUERY M ordered after rb: {m_after_ord}")
        h.check(sentinel_ord["rows"] == [["1", "90"]], f"COM_QUERY sentinel E.t: {sentinel_ord}")
        ping_res = my_m.ping()
        h.check(bool(ping_res["ok"]), f"COM_QUERY M ping after rb: {ping_res}")

        pg_after_rb = _pg_observe_stage(
            h,
            pg_a,
            pg_sel_stmt,
            pg_desc_field,
            expected_v=10,
            target_app_name=f"coexist_t6_q_rb_{mode_slug}",
            initial_app_name=initial_app_name,
        )
        h.record_stage(
            cid,
            "rollback_and_recovery",
            "dual",
            {
                "rollback_status_flags": rb_res["status_flags"],
                "rollback_in_trans": _in_trans(rb_res),
                "mysql_after_plain": m_after_plain_obs,
                "mysql_after_prepared": m_after_prep_obs,
                "mysql_after_ordered": m_after_ord,
                "mysql_ping_ok": ping_res["ok"],
                "pg_after_rollback": pg_after_rb,
                "sentinel_e_ordered": sentinel_ord,
            },
            capability=CAPABILITY,
        )

        # Stage 4: Fresh independent observers verify rollback BEFORE explicit baseline restore.
        indep_rolled_back = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.reset_business_rows(my_m, d_val=10, e_val=90)
        indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.record_stage(
            cid,
            "independent_observer_and_restore",
            "dual",
            {
                "rolled_back_snapshot": indep_rolled_back,
                "restored_snapshot": indep_restored,
            },
            capability=CAPABILITY,
        )

        ref_diff = _compare_with_references(
            h,
            "com_query",
            pg_ref,
            my_ref,
            {
                "begin_in_trans": _in_trans(begin_res),
                "update_affected_rows": upd_res["affected_rows"],
                "update_in_trans": _in_trans(upd_res),
                "writer_before_err_val": m_before_err_val,
                "writer_before_err_in_trans": m_before_err_obs["in_trans"],
                "dup_error_code": dup_err["error_code"],
                "dup_sqlstate": dup_err["sqlstate"],
                "writer_after_err_val": m_after_err_val,
                "writer_after_err_in_trans": m_after_err_obs["in_trans"],
                "rollback_in_trans": _in_trans(rb_res),
                "writer_after_rb_val": m_after_plain_val,
                "writer_after_rb_in_trans": m_after_plain_obs["in_trans"],
            },
            m_after_plain_obs["column_meta"],
            pg_during_err,
        )

        h.record_case(
            cid,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "identity": identity,
                "mysql_begin_status_flags": begin_res["status_flags"],
                "mysql_update_affected_rows": upd_res["affected_rows"],
                "mysql_update_status_flags": upd_res["status_flags"],
                "mysql_self_read_before_err": m_before_err_obs,
                "pg_after_update": pg_after_upd,
                "mysql_dup_error": dup_err,
                "mysql_self_read_after_err": m_after_err_obs,
                "pg_during_mysql_err": pg_during_err,
                "mysql_rollback_status_flags": rb_res["status_flags"],
                "post_rollback": {
                    "mysql_plain": m_after_plain_obs,
                    "mysql_prepared": m_after_prep_obs,
                    "mysql_ordered": m_after_ord,
                    "pg_observe": pg_after_rb,
                    "sentinel_e": sentinel_ord,
                },
                "independent_observer": indep_rolled_back,
                "reference_diff": ref_diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        return cid
    finally:
        if m_in_tx:
            try:
                my_m.query("ROLLBACK")
            except Exception as err:
                h.cleanup_errors.append(f"t6_query_rollback: {err}")
        try:
            h.pg_exec_ok(pg_a, "RESET application_name")
        except Exception as err:
            h.cleanup_errors.append(f"t6_reset_app: {err}")


def _run_com_stmt_dup_pk_case(
    h: CoexistHarness,
    mode_name: str,
    pg_a: Any,
    my_m: MysqlWireClient,
    pg_sel_stmt: str,
    pg_desc_field: dict[str, Any],
    initial_app_name: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    mode_slug = mode_name.replace(".", "_")
    cid = f"t6_com_stmt_dup_pk_{mode_name}"
    m_in_tx = False
    upd_stmt_id: int | None = None
    ins_stmt_id: int | None = None
    sel_stmt_id: int | None = None
    try:
        upd_sql = f"UPDATE `{h.db_d}`.`t` SET v = ? WHERE id = ?"
        ins_sql = f"INSERT INTO `{h.db_d}`.`t` (id, v) VALUES (?, ?)"
        sel_sql = f"SELECT v FROM `{h.db_d}`.`t` WHERE id = ?"

        prep_upd = my_m.stmt_prepare(upd_sql)
        h.check(
            bool(prep_upd["ok"]) and prep_upd["num_params"] == 2 and prep_upd["warnings"] == 0,
            f"COM_STMT prepare upd: {prep_upd}",
        )
        upd_stmt_id = prep_upd["stmt_id"]

        prep_ins = my_m.stmt_prepare(ins_sql)
        h.check(
            bool(prep_ins["ok"]) and prep_ins["num_params"] == 2 and prep_ins["warnings"] == 0,
            f"COM_STMT prepare ins: {prep_ins}",
        )
        ins_stmt_id = prep_ins["stmt_id"]

        prep_sel = my_m.stmt_prepare(sel_sql)
        h.check(
            bool(prep_sel["ok"])
            and prep_sel["num_params"] == 1
            and prep_sel["num_columns"] == 1
            and prep_sel["warnings"] == 0,
            f"COM_STMT prepare sel: {prep_sel}",
        )
        sel_stmt_id = prep_sel["stmt_id"]

        h.record_stage(
            cid,
            "init_and_prepare",
            "dual",
            {
                "mode": mode_name,
                "pg_describe_select_field": pg_desc_field,
                "mysql_prepare_update": {
                    "sql": upd_sql,
                    "stmt_id": upd_stmt_id,
                    "num_params": prep_upd["num_params"],
                    "param_defs": prep_upd["param_defs"],
                    "warnings": prep_upd["warnings"],
                },
                "mysql_prepare_insert": {
                    "sql": ins_sql,
                    "stmt_id": ins_stmt_id,
                    "num_params": prep_ins["num_params"],
                    "param_defs": prep_ins["param_defs"],
                    "warnings": prep_ins["warnings"],
                },
                "mysql_prepare_select": {
                    "sql": sel_sql,
                    "stmt_id": sel_stmt_id,
                    "num_params": prep_sel["num_params"],
                    "num_columns": prep_sel["num_columns"],
                    "param_defs": prep_sel["param_defs"],
                    "column_defs": prep_sel["column_defs"],
                    "warnings": prep_sel["warnings"],
                },
            },
            capability=CAPABILITY,
        )

        # Stage 1: M BEGIN + COM_STMT_EXECUTE UPDATE v=13; M reads 13; PG A stays I & reads 10.
        begin_res = h.mysql_ok(my_m, "BEGIN")
        m_in_tx = True
        h.check(
            _in_trans(begin_res) and begin_res["warnings"] == 0,
            f"COM_STMT BEGIN status: {begin_res}",
        )

        exec_upd = my_m.stmt_execute(
            upd_stmt_id, [(MYSQL_TYPE_LONG, 13), (MYSQL_TYPE_LONG, 1)]
        )
        h.check(
            bool(exec_upd["ok"])
            and exec_upd["affected_rows"] == 1
            and _in_trans(exec_upd)
            and exec_upd["warnings"] == 0,
            f"COM_STMT execute upd: {exec_upd}",
        )
        m_stmt_before_val, m_stmt_before_obs = _read_mysql_v_stmt_once(
            h, my_m, sel_stmt_id, sel_sql
        )
        m_q_before_val, m_q_before_obs = _read_mysql_v(h, my_m, h.db_d, "t")
        m_ord_before = h.mysql_read_ordered_rows(my_m, h.db_d, "t")
        h.check(
            m_stmt_before_val == 13 and m_stmt_before_obs["in_trans"],
            f"COM_STMT M stmt before err: {m_stmt_before_obs}",
        )
        h.check(
            m_q_before_val == 13 and m_q_before_obs["in_trans"],
            f"COM_STMT M query before err: {m_q_before_obs}",
        )
        h.check(m_ord_before["rows"] == [["1", "13"]], f"COM_STMT M ord before err: {m_ord_before}")

        pg_after_upd = _pg_observe_stage(
            h,
            pg_a,
            pg_sel_stmt,
            pg_desc_field,
            expected_v=10,
            target_app_name=f"coexist_t6_s_upd_{mode_slug}",
            initial_app_name=initial_app_name,
        )
        h.record_stage(
            cid,
            "begin_and_update",
            "dual",
            {
                "begin_status_flags": begin_res["status_flags"],
                "begin_in_trans": _in_trans(begin_res),
                "update_stmt_id": upd_stmt_id,
                "update_param_types": [MYSQL_TYPE_LONG, MYSQL_TYPE_LONG],
                "update_param_values": [13, 1],
                "update_affected_rows": exec_upd["affected_rows"],
                "update_status_flags": exec_upd["status_flags"],
                "update_in_trans": _in_trans(exec_upd),
                "mysql_stmt_before_err": m_stmt_before_obs,
                "mysql_query_before_err": m_q_before_obs,
                "mysql_ordered_before_err": m_ord_before,
                "pg_observe_after_update": pg_after_upd,
            },
            capability=CAPABILITY,
        )

        # Stage 2: COM_STMT_EXECUTE duplicate PK INSERT (1, 99) -> 1062 / 23000 (never 25P02).
        exec_dup_raw = my_m.stmt_execute(
            ins_stmt_id, [(MYSQL_TYPE_LONG, 1), (MYSQL_TYPE_LONG, 99)]
        )
        dup_err = _assert_mysql_dup_pk_err(h, exec_dup_raw, f"COM_STMT dup PK ({mode_name})")

        # Same prepared SELECT + plain COM_QUERY still read uncommitted 13 with IN_TRANS=True.
        m_stmt_after_err_val, m_stmt_after_err_obs = _read_mysql_v_stmt_once(
            h, my_m, sel_stmt_id, sel_sql
        )
        m_q_after_err_val, m_q_after_err_obs = _read_mysql_v(h, my_m, h.db_d, "t")
        m_ord_after_err = h.mysql_read_ordered_rows(my_m, h.db_d, "t")
        h.check(
            m_stmt_after_err_val == 13 and m_stmt_after_err_obs["in_trans"],
            f"COM_STMT M stmt after err must keep 13 & IN_TRANS: {m_stmt_after_err_obs}",
        )
        h.check(
            m_q_after_err_val == 13 and m_q_after_err_obs["in_trans"],
            f"COM_STMT M query after err must keep 13 & IN_TRANS: {m_q_after_err_obs}",
        )
        h.check(
            m_ord_after_err["rows"] == [["1", "13"]],
            f"COM_STMT M ord after err: {m_ord_after_err}",
        )

        pg_during_err = _pg_observe_stage(
            h,
            pg_a,
            pg_sel_stmt,
            pg_desc_field,
            expected_v=10,
            target_app_name=f"coexist_t6_s_err_{mode_slug}",
            initial_app_name=initial_app_name,
        )
        h.record_stage(
            cid,
            "dup_pk_error_and_pg_unpolluted",
            "dual",
            {
                "insert_stmt_id": ins_stmt_id,
                "insert_param_types": [MYSQL_TYPE_LONG, MYSQL_TYPE_LONG],
                "insert_param_values": [1, 99],
                "mysql_stmt_dup_error": dup_err,
                "mysql_stmt_after_err": m_stmt_after_err_obs,
                "mysql_query_after_err": m_q_after_err_obs,
                "mysql_ordered_after_err": m_ord_after_err,
                "pg_during_mysql_err": pg_during_err,
            },
            capability=CAPABILITY,
        )

        # Stage 3: M explicit ROLLBACK -> re-execute SAME prepared SELECT + plain SELECT + PG A.
        rb_res = h.mysql_ok(my_m, "ROLLBACK")
        m_in_tx = False
        h.check(
            (not _in_trans(rb_res)) and rb_res["warnings"] == 0,
            f"COM_STMT ROLLBACK status: {rb_res}",
        )

        m_stmt_after_rb_val, m_stmt_after_rb_obs = _read_mysql_v_stmt_once(
            h, my_m, sel_stmt_id, sel_sql
        )
        m_q_after_rb_val, m_q_after_rb_obs = _read_mysql_v(h, my_m, h.db_d, "t")
        m_ord_after_rb = h.mysql_read_ordered_rows(my_m, h.db_d, "t")
        sentinel_ord = h.mysql_read_ordered_rows(my_m, h.db_e, "t")
        h.check(
            m_stmt_after_rb_val == 10 and (not m_stmt_after_rb_obs["in_trans"]),
            f"COM_STMT M same-stmt after rb: {m_stmt_after_rb_obs}",
        )
        h.check(
            m_q_after_rb_val == 10 and (not m_q_after_rb_obs["in_trans"]),
            f"COM_STMT M query after rb: {m_q_after_rb_obs}",
        )
        h.check(
            m_ord_after_rb["rows"] == [["1", "10"]],
            f"COM_STMT M ord after rb: {m_ord_after_rb}",
        )
        h.check(sentinel_ord["rows"] == [["1", "90"]], f"COM_STMT sentinel E.t: {sentinel_ord}")

        pg_after_rb = _pg_observe_stage(
            h,
            pg_a,
            pg_sel_stmt,
            pg_desc_field,
            expected_v=10,
            target_app_name=f"coexist_t6_s_rb_{mode_slug}",
            initial_app_name=initial_app_name,
        )

        # Close all 3 prepared statements and confirm MySQL connection health with COM_PING.
        my_m.stmt_close(upd_stmt_id)
        upd_stmt_id = None
        my_m.stmt_close(ins_stmt_id)
        ins_stmt_id = None
        my_m.stmt_close(sel_stmt_id)
        sel_stmt_id = None
        ping_res = my_m.ping()
        h.check(bool(ping_res["ok"]), f"COM_STMT M ping after stmt_close: {ping_res}")

        h.record_stage(
            cid,
            "rollback_and_recovery",
            "dual",
            {
                "rollback_status_flags": rb_res["status_flags"],
                "rollback_in_trans": _in_trans(rb_res),
                "mysql_stmt_after_same_object": m_stmt_after_rb_obs,
                "mysql_query_after": m_q_after_rb_obs,
                "mysql_after_ordered": m_ord_after_rb,
                "mysql_ping_ok": ping_res["ok"],
                "pg_after_rollback": pg_after_rb,
                "sentinel_e_ordered": sentinel_ord,
            },
            capability=CAPABILITY,
        )

        # Stage 4: Fresh independent observers verify rollback BEFORE explicit baseline restore.
        indep_rolled_back = _verify_independent_observers(
            h, expected_d=10, expected_e=90, also_mysql_prepared=True
        )
        h.reset_business_rows(my_m, d_val=10, e_val=90)
        indep_restored = _verify_independent_observers(
            h, expected_d=10, expected_e=90, also_mysql_prepared=True
        )
        h.record_stage(
            cid,
            "independent_observer_and_restore",
            "dual",
            {
                "rolled_back_snapshot": indep_rolled_back,
                "restored_snapshot": indep_restored,
            },
            capability=CAPABILITY,
        )

        ref_diff = _compare_with_references(
            h,
            "com_stmt",
            pg_ref,
            my_ref,
            {
                "begin_in_trans": _in_trans(begin_res),
                "update_affected_rows": exec_upd["affected_rows"],
                "update_in_trans": _in_trans(exec_upd),
                "writer_before_err_val": m_stmt_before_val,
                "writer_before_err_in_trans": m_stmt_before_obs["in_trans"],
                "dup_error_code": dup_err["error_code"],
                "dup_sqlstate": dup_err["sqlstate"],
                "writer_after_err_val": m_stmt_after_err_val,
                "writer_after_err_in_trans": m_stmt_after_err_obs["in_trans"],
                "rollback_in_trans": _in_trans(rb_res),
                "writer_after_rb_val": m_stmt_after_rb_val,
                "writer_after_rb_in_trans": m_stmt_after_rb_obs["in_trans"],
            },
            m_stmt_after_rb_obs["column_meta"],
            pg_during_err,
        )

        h.record_case(
            cid,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "mysql_begin_status_flags": begin_res["status_flags"],
                "mysql_update_affected_rows": exec_upd["affected_rows"],
                "mysql_update_status_flags": exec_upd["status_flags"],
                "mysql_stmt_before_err": m_stmt_before_obs,
                "pg_after_update": pg_after_upd,
                "mysql_stmt_dup_error": dup_err,
                "mysql_stmt_after_err": m_stmt_after_err_obs,
                "mysql_query_after_err": m_q_after_err_obs,
                "pg_during_mysql_err": pg_during_err,
                "mysql_rollback_status_flags": rb_res["status_flags"],
                "post_rollback": {
                    "mysql_stmt_same_object": m_stmt_after_rb_obs,
                    "mysql_plain": m_q_after_rb_obs,
                    "mysql_ordered": m_ord_after_rb,
                    "pg_observe": pg_after_rb,
                    "sentinel_e": sentinel_ord,
                },
                "independent_observer": indep_rolled_back,
                "reference_diff": ref_diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        return cid
    finally:
        for sid, label in (
            (upd_stmt_id, "upd"),
            (ins_stmt_id, "ins"),
            (sel_stmt_id, "sel"),
        ):
            if sid is not None:
                try:
                    my_m.stmt_close(sid)
                except Exception as err:
                    h.cleanup_errors.append(f"t6_close_{label}_stmt: {err}")
        if m_in_tx:
            try:
                my_m.query("ROLLBACK")
            except Exception as err:
                h.cleanup_errors.append(f"t6_stmt_rollback: {err}")
        try:
            h.pg_exec_ok(pg_a, "RESET application_name")
        except Exception as err:
            h.cleanup_errors.append(f"t6_stmt_reset_app: {err}")


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_06_mysql_failed",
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

        for mode_name, extra_params in h.protocol_modes():
            mode_slug = mode_name.replace(".", "_")
            pg_a = h.open_pg(dbname=db_d, extra_params=extra_params)
            my_m = h.open_mysql(database=db_d)
            try:
                h.configure_rc_isolation(pg_a, my_m)
                h.reset_business_rows(my_m, d_val=10, e_val=90)
                identity, initial_app_name = _verify_mapping_and_identity(
                    h, pg_a, my_m, mode_name
                )

                pg_sel_stmt = f"pg20_t6_sel_{mode_slug}"
                pg_sel_sql = "SELECT v FROM public.t WHERE id = $1::int4"
                pg_prep = h.pg_prepare(pg_a, pg_sel_stmt, pg_sel_sql, [OID_INT4])
                h.check(pg_prep["status"] == PGRES_COMMAND_OK, f"PG prepare sel: {pg_prep}")
                pg_desc = h.pg_describe_prepared(pg_a, pg_sel_stmt)
                h.check(
                    pg_desc["status"] == PGRES_COMMAND_OK and len(pg_desc["fields"]) == 1,
                    f"PG describe sel: {pg_desc}",
                )
                pg_desc_field = pg_field_meta(pg_desc)[0]
                h.check(
                    pg_desc_field["name"] == "v"
                    and pg_desc_field["oid"] == OID_INT4
                    and pg_desc_field["size"] == 4,
                    f"PG describe sel field: {pg_desc_field}",
                )

                try:
                    q_cid = _run_com_query_dup_pk_case(
                        h,
                        mode_name,
                        pg_a,
                        my_m,
                        identity,
                        pg_sel_stmt,
                        pg_desc_field,
                        initial_app_name,
                        pg_ref_results,
                        my_ref_results,
                        both_refs_replayed,
                        both_refs_exact,
                    )
                    business_case_ids.append(q_cid)

                    s_cid = _run_com_stmt_dup_pk_case(
                        h,
                        mode_name,
                        pg_a,
                        my_m,
                        pg_sel_stmt,
                        pg_desc_field,
                        initial_app_name,
                        pg_ref_results,
                        my_ref_results,
                        both_refs_replayed,
                        both_refs_exact,
                    )
                    business_case_ids.append(s_cid)
                finally:
                    try:
                        h.pg_exec_ok(pg_a, f"DEALLOCATE {pg_sel_stmt}")
                    except Exception as err:
                        h.cleanup_errors.append(f"t6_deallocate_{pg_sel_stmt}: {err}")
            finally:
                try:
                    my_m.query("ROLLBACK")
                except Exception as err:
                    h.cleanup_errors.append(f"t6_mode_mysql_rollback: {err}")
                if h.pg_tx_status(pg_a) in ("T", "E"):
                    h.pg_exec(pg_a, "ROLLBACK")
                h.close_pg(pg_a)
                h.close_mysql(my_m)

        # Independent fresh connections verify clean baseline prior to fixture DROP
        final_clean = _verify_independent_observers(
            h, expected_d=10, expected_e=90, also_mysql_prepared=True
        )
        h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "t6_final_clean_state",
            final_clean,
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )


if __name__ == "__main__":
    main()
