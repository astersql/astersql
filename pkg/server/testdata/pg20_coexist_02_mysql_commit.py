# Copyright 2026 AsterSQL.
"""Task 2 acceptance script: MySQL commit visibility to PostgreSQL on the same server."""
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
    build_close,
    build_describe,
    build_parse,
    mysql_col_meta,
    parse_coexist_args,
    parse_param_desc,
    parse_row_desc,
    pg_field_meta,
)

CAPABILITY = "SESSION-TXN.mysql_commit_to_pg"
MYSQL_SERVER_STATUS_IN_TRANS = 0x0001
HEX_INT4_10 = struct.pack("!i", 10).hex()  # "0000000a"
HEX_INT4_11 = struct.pack("!i", 11).hex()  # "0000000b"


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


def _assert_mysql_tx_flag(
    h: CoexistHarness, res: dict[str, Any], expected_in_trans: bool, label: str
) -> dict[str, Any]:
    h.check(bool(res["ok"]), f"{label} not ok: {res}")
    h.check(res["warnings"] == 0, f"{label} warnings != 0: {res}")
    status_flags = int(res["status_flags"])
    in_trans = bool(status_flags & MYSQL_SERVER_STATUS_IN_TRANS)
    h.check(
        in_trans == expected_in_trans,
        f"{label} SERVER_STATUS_IN_TRANS mismatch: expected={expected_in_trans} got={in_trans} status_flags=0x{status_flags:04x} res={res}",
    )
    return {
        "affected_rows": res.get("affected_rows", 0),
        "status_flags": status_flags,
        "in_trans": in_trans,
        "warnings": res["warnings"],
    }


def _read_pg_v_simple(
    h: CoexistHarness, pg: Any, table: str = "public.t"
) -> tuple[int, dict[str, Any]]:
    h.check(h.pg_tx_status(pg) == "I", f"PG simple pre-status: {h.pg_tx_status(pg)}")
    sql = f"SELECT v FROM {table} WHERE id = 1"
    obs = h.pg_exec_ok(pg, sql)
    meta = _assert_pg_int4_field(h, obs, "v", 0)
    h.check(len(obs["rows_text"]) == 1 and len(obs["rows_text"][0]) == 1, f"PG simple rows: {obs}")
    val = int(obs["rows_text"][0][0])
    h.check(h.pg_tx_status(pg) == "I", f"PG simple post-status: {h.pg_tx_status(pg)}")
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
    h.check(h.pg_tx_status(pg) == "I", f"PG params pre-status: {h.pg_tx_status(pg)}")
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
    h.check(len(obs["rows"]) == 1 and len(obs["rows"][0]) == 1, f"PG params rows: {obs}")
    if result_format == 0:
        val = int(obs["rows_text"][0][0])
    else:
        raw = bytes.fromhex(obs["rows"][0][0])
        h.check(len(raw) == 4, f"PG binary int4 len: {raw!r}")
        (val,) = struct.unpack("!i", raw)
    h.check(h.pg_tx_status(pg) == "I", f"PG params post-status: {h.pg_tx_status(pg)}")
    return val, {
        "sql": sql,
        "param_oid": OID_INT4,
        "param_format": pfmts[0],
        "result_format": result_format,
        "value": val,
        "row_count": len(obs["rows"]),
        "col_count": len(obs["fields"]),
        "command": obs["command"],
        "cmd_tuples": obs["cmd_tuples"],
        "raw_hex": obs["rows"][0][0],
        "field_meta": meta,
        "tx_status": h.pg_tx_status(pg),
    }


def _read_pg_v_prepared(
    h: CoexistHarness,
    pg: Any,
    stmt_name: str,
    result_format: int,
    desc_field: dict[str, Any] | None = None,
) -> tuple[int, dict[str, Any]]:
    h.check(h.pg_tx_status(pg) == "I", f"PG prepared pre-status: {h.pg_tx_status(pg)}")
    pvals: list[str | bytes | None] = ["1"] if result_format == 0 else [struct.pack("!i", 1)]
    pfmts = [0] if result_format == 0 else [1]
    obs = h.pg_exec_prepared(pg, stmt_name, pvals, pfmts, result_format)
    meta = _assert_pg_int4_field(h, obs, "v", result_format)
    if desc_field is not None:
        for k in ("name", "oid", "size", "mod", "table", "attribute"):
            h.check(
                meta[k] == desc_field[k],
                f"PG prepared meta mismatch on {k}: {meta} vs {desc_field}",
            )
    h.check(len(obs["rows"]) == 1 and len(obs["rows"][0]) == 1, f"PG prepared rows: {obs}")
    if result_format == 0:
        val = int(obs["rows_text"][0][0])
    else:
        raw = bytes.fromhex(obs["rows"][0][0])
        h.check(len(raw) == 4, f"PG prepared binary int4 len: {raw!r}")
        (val,) = struct.unpack("!i", raw)
    h.check(h.pg_tx_status(pg) == "I", f"PG prepared post-status: {h.pg_tx_status(pg)}")
    return val, {
        "stmt_name": stmt_name,
        "param_format": pfmts[0],
        "result_format": result_format,
        "value": val,
        "row_count": len(obs["rows"]),
        "col_count": len(obs["fields"]),
        "command": obs["command"],
        "cmd_tuples": obs["cmd_tuples"],
        "raw_hex": obs["rows"][0][0],
        "field_meta": meta,
        "tx_status": h.pg_tx_status(pg),
    }


def _read_mysql_v(
    h: CoexistHarness, mysql: Any, db: str | None = None, table: str = "t"
) -> tuple[int, dict[str, Any]]:
    target_db = db or h.db_d
    sql = f"SELECT v FROM `{target_db}`.`{table}` WHERE id = 1"
    res = h.mysql_ok(mysql, sql)
    meta = _assert_mysql_int_col(h, res, "v")
    h.check(len(res["rows"]) == 1 and len(res["rows"][0]) == 1, f"MySQL rows: {res}")
    val = int(res["rows"][0][0])
    status_flags = int(res["status_flags"])
    return val, {
        "sql": sql,
        "value": val,
        "row_count": len(res["rows"]),
        "col_count": len(res["columns"]),
        "warnings": res["warnings"],
        "status_flags": status_flags,
        "in_trans": bool(status_flags & MYSQL_SERVER_STATUS_IN_TRANS),
        "column_meta": meta,
    }


def _read_mysql_v_stmt(
    h: CoexistHarness, mysql: Any, stmt_id: int, sql: str
) -> tuple[int, dict[str, Any]]:
    res = mysql.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
    meta = _assert_mysql_int_col(h, res, "v")
    h.check(len(res["rows"]) == 1 and len(res["rows"][0]) == 1, f"MySQL stmt rows: {res}")
    val = int(res["rows"][0][0])
    status_flags = int(res["status_flags"])
    return val, {
        "sql": sql,
        "stmt_id": stmt_id,
        "param_types": [MYSQL_TYPE_LONG],
        "param_values": [1],
        "value": val,
        "row_count": len(res["rows"]),
        "col_count": len(res["columns"]),
        "warnings": res["warnings"],
        "status_flags": status_flags,
        "in_trans": bool(status_flags & MYSQL_SERVER_STATUS_IN_TRANS),
        "column_meta": meta,
    }


def _verify_mapping_and_identity(
    h: CoexistHarness, pg: Any, mysql: Any, mode_name: str
) -> dict[str, Any]:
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

    return {
        "mode": mode_name,
        "server_pid": h.server_pid,
        "pg_port": h.pg_port,
        "mysql_port": h.mysql_port,
        "pg_session": pg_ctx,
        "mysql_session": my_ctx,
        "pg_d_ordered_init": pg_init_ordered,
        "mysql_catalog_rows": my_cat["rows"],
        "mysql_d_ordered_init": my_d_ordered,
        "mysql_e_ordered_sentinel": my_e_ordered,
    }


def _verify_independent_observers(
    h: CoexistHarness, expected_d: int, expected_e: int
) -> dict[str, Any]:
    """Open fresh independent PG and MySQL connections to verify committed/restored rows."""
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql()
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        pg_rows = h.pg_read_ordered_rows(pg_obs, "public.t")
        pg_bin_val, pg_bin_obs = _read_pg_v_params(h, pg_obs, result_format=1)
        expected_hex = struct.pack("!i", expected_d).hex()
        my_d_rows = h.mysql_read_ordered_rows(my_obs, h.db_d, "t")
        my_e_rows = h.mysql_read_ordered_rows(my_obs, h.db_e, "t")
        h.check(
            pg_rows["rows_text"] == [["1", str(expected_d)]],
            f"independent PG observer mismatch: expected {expected_d}, got {pg_rows}",
        )
        h.check(
            pg_bin_val == expected_d and pg_bin_obs["raw_hex"] == expected_hex,
            f"independent PG binary mismatch: expected {expected_d}/{expected_hex}, got {pg_bin_obs}",
        )
        h.check(
            my_d_rows["rows"] == [["1", str(expected_d)]],
            f"independent MySQL D.t observer mismatch: expected {expected_d}, got {my_d_rows}",
        )
        h.check(
            my_e_rows["rows"] == [["1", str(expected_e)]],
            f"independent MySQL E.t sentinel mismatch: expected {expected_e}, got {my_e_rows}",
        )
        return {
            "pg_backend_pid": h.pq.backend_pid(pg_obs),
            "mysql_connection_id": my_obs.connection_id,
            "pg_d_ordered": pg_rows,
            "pg_d_binary": pg_bin_obs,
            "mysql_d_ordered": my_d_rows,
            "mysql_e_ordered": my_e_rows,
        }
    finally:
        h.close_pg(pg_obs)
        h.close_mysql(my_obs)


def _collect_wire_describe_evidence(h: CoexistHarness) -> None:
    """Capture wire-level ParameterDescription and RowDescription across v3.0 and v3.2."""
    for proto_ver, label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
        wire = h.open_pg_wire(dbname=h.db_d, version=proto_ver)
        try:
            wire.send_msg(
                b"P",
                build_parse(
                    "w_sel_param",
                    "SELECT v FROM public.t WHERE id = $1::int4",
                    [OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_sel_param"))
            wire.send_msg(
                b"P",
                build_parse(
                    "w_sel_ord",
                    "SELECT id, v FROM public.t ORDER BY id",
                    [],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_sel_ord"))
            wire.send_msg(b"C", build_close("S", "w_sel_param"))
            wire.send_msg(b"C", build_close("S", "w_sel_ord"))
            wire.send_msg(b"S", b"")
            msgs = wire.read_until_ready()
            h.check(bool(msgs) and msgs[-1] == (b"Z", b"I"), f"wire describe Z: {msgs}")
            h.check(not any(tag == b"E" for tag, _ in msgs), f"wire describe error: {msgs}")

            param_descs = [parse_param_desc(body) for tag, body in msgs if tag == b"t"]
            row_descs = [parse_row_desc(body) for tag, body in msgs if tag == b"T"]
            h.check(param_descs == [[OID_INT4], []], f"param_descs: {param_descs}")
            h.check(len(row_descs) == 2, f"row_descs count: {row_descs}")
            h.check(len(row_descs[0]) == 1 and row_descs[0][0]["name"] == "v", f"row_desc[0]: {row_descs[0]}")
            h.check(row_descs[0][0]["oid"] == OID_INT4 and row_descs[0][0]["size"] == 4, f"row_desc[0]: {row_descs[0]}")
            h.check(
                [c["name"] for c in row_descs[1]] == ["id", "v"]
                and [c["oid"] for c in row_descs[1]] == [OID_INT4, OID_INT4],
                f"row_desc[1]: {row_descs[1]}",
            )

            h.record_case(
                f"mysql_commit_wire_describe_{label}",
                {
                    "protocol": label,
                    "sel_param_oids": param_descs[0],
                    "sel_ord_param_oids": param_descs[1],
                    "sel_param_row_desc": row_descs[0],
                    "sel_ord_row_desc": row_descs[1],
                },
                category="probe",
                capability=CAPABILITY,
                dialect="pg",
                local_passed=True,
                cleanup_verified=True,
            )
        finally:
            h.close_pg_wire(wire)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay COM_QUERY and COM_STMT_EXECUTE commit visibility on real MySQL 8 reference
    using TWO independent connections (writer M1 + observer M2) and a dedicated database."""
    my_ref_w = h.open_mysql_reference()
    if my_ref_w is None:
        return None
    my_ref_obs = h.open_mysql_reference_extra()
    h.check(my_ref_obs is not None, "MySQL reference observer connection failed")

    ref_db = f"pg20_ref_t2_{h.server_pid}_{h.mysql_port}"
    created = False
    in_tx = False
    prep_upd_id: int | None = None
    prep_sel_w_id: int | None = None
    prep_sel_obs_id: int | None = None
    results: dict[str, Any] = {
        "database": ref_db,
        "version": h.reference_info.get("mysql", {}).get("version", ""),
    }
    try:
        for conn in (my_ref_w, my_ref_obs):
            h.mysql_ok(conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            h.mysql_ok(conn, "SET autocommit = 1")
            iso = h.mysql_ok(conn, "SELECT @@transaction_isolation, @@autocommit")
            h.check(iso["rows"] == [["READ-COMMITTED", "1"]], f"MySQL ref iso: {iso}")

        h.mysql_ok(my_ref_w, f"CREATE DATABASE `{ref_db}`")
        created = True
        h.mysql_ok(my_ref_w, f"CREATE TABLE `{ref_db}`.t (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref_w, f"INSERT INTO `{ref_db}`.t VALUES (1, 10)")

        # 1. Reference COM_QUERY path
        beg_q = h.mysql_ok(my_ref_w, "BEGIN")
        in_tx = True
        beg_q_tx = _assert_mysql_tx_flag(h, beg_q, True, "mysql_ref com_query BEGIN")
        upd_q = h.mysql_ok(my_ref_w, f"UPDATE `{ref_db}`.t SET v = 11 WHERE id = 1")
        h.check(upd_q["affected_rows"] == 1, f"MySQL ref com_query upd: {upd_q}")
        upd_q_tx = _assert_mysql_tx_flag(h, upd_q, True, "mysql_ref com_query UPDATE")

        w_in_tx_val, w_in_tx_obs = _read_mysql_v(h, my_ref_w, ref_db, "t")
        o_before_val, o_before_obs = _read_mysql_v(h, my_ref_obs, ref_db, "t")
        h.check(w_in_tx_val == 11 and w_in_tx_obs["in_trans"], f"MySQL ref com_query writer: {w_in_tx_obs}")
        h.check(o_before_val == 10 and not o_before_obs["in_trans"], f"MySQL ref com_query observer before: {o_before_obs}")

        com_q = h.mysql_ok(my_ref_w, "COMMIT")
        in_tx = False
        com_q_tx = _assert_mysql_tx_flag(h, com_q, False, "mysql_ref com_query COMMIT")

        w_after_val, w_after_obs = _read_mysql_v(h, my_ref_w, ref_db, "t")
        o_after_val, o_after_obs = _read_mysql_v(h, my_ref_obs, ref_db, "t")
        h.check(w_after_val == 11 and not w_after_obs["in_trans"], f"MySQL ref com_query writer after: {w_after_obs}")
        h.check(o_after_val == 11 and not o_after_obs["in_trans"], f"MySQL ref com_query observer after: {o_after_obs}")

        rst_q = h.mysql_ok(my_ref_w, f"UPDATE `{ref_db}`.t SET v = 10 WHERE id = 1")
        h.check(rst_q["affected_rows"] == 1, f"MySQL ref com_query restore: {rst_q}")

        results["com_query"] = {
            "begin": beg_q_tx,
            "update": upd_q_tx,
            "commit": com_q_tx,
            "writer_in_tx": w_in_tx_obs,
            "observer_before_commit": o_before_obs,
            "writer_after_commit": w_after_obs,
            "observer_after_commit": o_after_obs,
        }

        # 2. Reference COM_STMT_PREPARE / COM_STMT_EXECUTE / COM_STMT_CLOSE path
        upd_sql = f"UPDATE `{ref_db}`.t SET v = ? WHERE id = ?"
        sel_sql = f"SELECT v FROM `{ref_db}`.t WHERE id = ?"
        prep_upd = my_ref_w.stmt_prepare(upd_sql)
        h.check(
            bool(prep_upd["ok"]) and prep_upd["num_params"] == 2 and prep_upd["warnings"] == 0,
            f"MySQL ref prep_upd: {prep_upd}",
        )
        prep_upd_id = prep_upd["stmt_id"]
        prep_sel_w = my_ref_w.stmt_prepare(sel_sql)
        h.check(
            bool(prep_sel_w["ok"]) and prep_sel_w["num_params"] == 1 and prep_sel_w["num_columns"] == 1,
            f"MySQL ref prep_sel_w: {prep_sel_w}",
        )
        prep_sel_w_id = prep_sel_w["stmt_id"]
        prep_sel_obs = my_ref_obs.stmt_prepare(sel_sql)
        h.check(
            bool(prep_sel_obs["ok"]) and prep_sel_obs["num_params"] == 1 and prep_sel_obs["num_columns"] == 1,
            f"MySQL ref prep_sel_obs: {prep_sel_obs}",
        )
        prep_sel_obs_id = prep_sel_obs["stmt_id"]

        beg_s = h.mysql_ok(my_ref_w, "BEGIN")
        in_tx = True
        beg_s_tx = _assert_mysql_tx_flag(h, beg_s, True, "mysql_ref com_stmt BEGIN")
        exec_upd = my_ref_w.stmt_execute(prep_upd_id, [(MYSQL_TYPE_LONG, 11), (MYSQL_TYPE_LONG, 1)])
        h.check(exec_upd["affected_rows"] == 1, f"MySQL ref stmt exec_upd: {exec_upd}")
        upd_s_tx = _assert_mysql_tx_flag(h, exec_upd, True, "mysql_ref com_stmt UPDATE")

        ws_in_tx_val, ws_in_tx_obs = _read_mysql_v_stmt(h, my_ref_w, prep_sel_w_id, sel_sql)
        os_before_val, os_before_obs = _read_mysql_v_stmt(h, my_ref_obs, prep_sel_obs_id, sel_sql)
        oq_before_val, oq_before_obs = _read_mysql_v(h, my_ref_obs, ref_db, "t")
        h.check(ws_in_tx_val == 11 and ws_in_tx_obs["in_trans"], f"MySQL ref stmt writer in-tx: {ws_in_tx_obs}")
        h.check(os_before_val == 10 and not os_before_obs["in_trans"], f"MySQL ref stmt obs before: {os_before_obs}")
        h.check(oq_before_val == 10 and not oq_before_obs["in_trans"], f"MySQL ref query obs before: {oq_before_obs}")

        com_s = h.mysql_ok(my_ref_w, "COMMIT")
        in_tx = False
        com_s_tx = _assert_mysql_tx_flag(h, com_s, False, "mysql_ref com_stmt COMMIT")

        ws_after_val, ws_after_obs = _read_mysql_v_stmt(h, my_ref_w, prep_sel_w_id, sel_sql)
        os_after_val, os_after_obs = _read_mysql_v_stmt(h, my_ref_obs, prep_sel_obs_id, sel_sql)
        oq_after_val, oq_after_obs = _read_mysql_v(h, my_ref_obs, ref_db, "t")
        h.check(ws_after_val == 11 and not ws_after_obs["in_trans"], f"MySQL ref stmt writer after: {ws_after_obs}")
        h.check(os_after_val == 11 and not os_after_obs["in_trans"], f"MySQL ref stmt obs after: {os_after_obs}")
        h.check(oq_after_val == 11 and not oq_after_obs["in_trans"], f"MySQL ref query obs after: {oq_after_obs}")

        rst_s = my_ref_w.stmt_execute(prep_upd_id, [(MYSQL_TYPE_LONG, 10), (MYSQL_TYPE_LONG, 1)])
        h.check(rst_s["affected_rows"] == 1, f"MySQL ref stmt restore: {rst_s}")
        _assert_mysql_tx_flag(h, rst_s, False, "mysql_ref com_stmt restore")

        my_ref_w.stmt_close(prep_upd_id)
        prep_upd_id = None
        my_ref_w.stmt_close(prep_sel_w_id)
        prep_sel_w_id = None
        my_ref_obs.stmt_close(prep_sel_obs_id)
        prep_sel_obs_id = None
        h.check(bool(my_ref_w.ping()["ok"]), "MySQL ref writer ping after stmt_close")
        h.check(bool(my_ref_obs.ping()["ok"]), "MySQL ref observer ping after stmt_close")

        results["com_stmt"] = {
            "begin": beg_s_tx,
            "update": upd_s_tx,
            "commit": com_s_tx,
            "writer_in_tx_stmt": ws_in_tx_obs,
            "observer_before_stmt": os_before_obs,
            "observer_before_query": oq_before_obs,
            "writer_after_stmt": ws_after_obs,
            "observer_after_stmt": os_after_obs,
            "observer_after_query": oq_after_obs,
        }

        h.mark_mysql_reference_replayed("mysql_commit_mysql_reference_replay")
        h.record_stage(
            "mysql_commit_reference",
            "mysql_dual_conn_replay",
            "mysql",
            results,
            capability=CAPABILITY,
        )
        return results
    finally:
        if in_tx:
            try:
                my_ref_w.query("ROLLBACK")
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref rollback failed: {err}")
        for conn, sid in (
            (my_ref_w, prep_upd_id),
            (my_ref_w, prep_sel_w_id),
            (my_ref_obs, prep_sel_obs_id),
        ):
            if conn is not None and sid is not None:
                try:
                    conn.stmt_close(sid)
                except Exception as err:
                    h.cleanup_errors.append(f"mysql_ref stmt_close failed: {err}")
        if created:
            try:
                h.mysql_ok(my_ref_w, f"DROP DATABASE IF EXISTS `{ref_db}`")
                chk = h.mysql_ok(
                    my_ref_w,
                    "SELECT SCHEMA_NAME FROM information_schema.schemata "
                    f"WHERE SCHEMA_NAME = '{ref_db}'",
                )
                if chk["rows"]:
                    h.cleanup_errors.append(f"mysql_ref db still exists: {ref_db}")
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref cleanup failed: {err}")
        if my_ref_obs is not None:
            h.close_mysql(my_ref_obs)
        h.close_mysql(my_ref_w)


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay PG observer query paths (Simple, PQexecParams text/binary, PQprepare/Describe/Exec)
    on real PG reference for v=10 (0000000a) and v=11 (0000000b) on a dedicated table."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    ref_table = f"pg20_ref_t2_{h.server_pid}_{h.pg_port}"
    created = False
    results: dict[str, Any] = {"table": ref_table}
    try:
        h.pg_exec_ok(
            pg_ref,
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
        )
        iso = h.pg_exec_ok(pg_ref, "SHOW transaction_isolation")["rows_text"][0][0]
        h.check(iso == "read committed", f"PG ref isolation mismatch: {iso}")

        h.pg_exec_ok(pg_ref, f"CREATE TABLE {ref_table} (id INT PRIMARY KEY, v INT)")
        created = True
        h.pg_exec_ok(pg_ref, f"INSERT INTO {ref_table} VALUES (1, 10)")

        sel_sql = f"SELECT v FROM {ref_table} WHERE id = $1::int4"
        h.check(
            h.pg_prepare(pg_ref, "ref_sel_t2", sel_sql, [OID_INT4])["status"] == PGRES_COMMAND_OK,
            "PG ref prepare sel",
        )
        desc_sel = h.pg_describe_prepared(pg_ref, "ref_sel_t2")
        h.check(desc_sel["status"] == PGRES_COMMAND_OK and len(desc_sel["fields"]) == 1, f"PG ref desc: {desc_sel}")
        ref_desc_field = pg_field_meta(desc_sel)[0]

        # Observe v=10 (0000000a)
        s10, s10_obs = _read_pg_v_simple(h, pg_ref, ref_table)
        t10, t10_obs = _read_pg_v_params(h, pg_ref, result_format=0, table=ref_table)
        b10, b10_obs = _read_pg_v_params(h, pg_ref, result_format=1, table=ref_table)
        pb10, pb10_obs = _read_pg_v_prepared(h, pg_ref, "ref_sel_t2", result_format=1, desc_field=ref_desc_field)
        ord10 = h.pg_read_ordered_rows(pg_ref, ref_table)
        h.check(
            s10 == 10 and t10 == 10 and b10 == 10 and pb10 == 10,
            f"PG ref v=10 mismatch: {(s10, t10, b10, pb10)}",
        )
        h.check(b10_obs["raw_hex"] == HEX_INT4_10 and pb10_obs["raw_hex"] == HEX_INT4_10, f"PG ref hex10: {b10_obs}")
        h.check(ord10["rows_text"] == [["1", "10"]], f"PG ref ord10: {ord10}")

        # Advance to v=11 and observe (0000000b)
        upd = h.pg_exec_ok(pg_ref, f"UPDATE {ref_table} SET v = 11 WHERE id = 1")
        h.check(upd["status"] == PGRES_COMMAND_OK and upd["cmd_tuples"] == "1", f"PG ref upd: {upd}")
        s11, s11_obs = _read_pg_v_simple(h, pg_ref, ref_table)
        t11, t11_obs = _read_pg_v_params(h, pg_ref, result_format=0, table=ref_table)
        b11, b11_obs = _read_pg_v_params(h, pg_ref, result_format=1, table=ref_table)
        pt11, pt11_obs = _read_pg_v_prepared(h, pg_ref, "ref_sel_t2", result_format=0, desc_field=ref_desc_field)
        pb11, pb11_obs = _read_pg_v_prepared(h, pg_ref, "ref_sel_t2", result_format=1, desc_field=ref_desc_field)
        ord11 = h.pg_read_ordered_rows(pg_ref, ref_table)
        h.check(
            s11 == 11 and t11 == 11 and b11 == 11 and pt11 == 11 and pb11 == 11,
            f"PG ref v=11 mismatch: {(s11, t11, b11, pt11, pb11)}",
        )
        h.check(b11_obs["raw_hex"] == HEX_INT4_11 and pb11_obs["raw_hex"] == HEX_INT4_11, f"PG ref hex11: {b11_obs}")
        h.check(ord11["rows_text"] == [["1", "11"]], f"PG ref ord11: {ord11}")

        results.update(
            {
                "describe_select_field": ref_desc_field,
                "v10": {
                    "simple": s10_obs,
                    "params_text": t10_obs,
                    "params_binary": b10_obs,
                    "prepared_binary": pb10_obs,
                    "ordered": ord10,
                },
                "v11": {
                    "simple": s11_obs,
                    "params_text": t11_obs,
                    "params_binary": b11_obs,
                    "prepared_text": pt11_obs,
                    "prepared_binary": pb11_obs,
                    "ordered": ord11,
                },
            }
        )

        exact_pg = h.mark_pg_reference_replayed("mysql_commit_pg_reference_replay")
        h.record_stage(
            "mysql_commit_reference",
            "pg_observer_protocol_replay",
            "pg",
            {
                "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
                "exact_target_180006": exact_pg,
                "results": results,
            },
            capability=CAPABILITY,
        )
        return results, exact_pg
    finally:
        if h.pg_tx_status(pg_ref) in ("T", "E"):
            h.pg_exec(pg_ref, "ROLLBACK")
        if created:
            try:
                h.pg_exec_ok(pg_ref, f"DROP TABLE IF EXISTS {ref_table}")
                chk = h.pg_exec_ok(
                    pg_ref,
                    f"SELECT tablename FROM pg_tables WHERE tablename = '{ref_table}'",
                )
                if chk["rows_text"]:
                    h.cleanup_errors.append(f"pg_ref table not dropped: {ref_table}")
            except Exception as err:
                h.cleanup_errors.append(f"pg_ref cleanup failed: {err}")
        h.close_pg(pg_ref)


def _compare_with_references(
    h: CoexistHarness,
    path_key: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    local_my_begin_tx: dict[str, Any],
    local_my_upd_tx: dict[str, Any],
    local_my_commit_tx: dict[str, Any],
    local_my_col: dict[str, Any],
    local_pg_before_bin: dict[str, Any],
    local_pg_after_bin: dict[str, Any],
    local_pg_after_simple: dict[str, Any],
) -> dict[str, Any]:
    diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
    if my_ref is not None and path_key in my_ref:
        ref_m = my_ref[path_key]
        h.check(
            local_my_begin_tx["in_trans"] == ref_m["begin"]["in_trans"]
            and local_my_upd_tx["in_trans"] == ref_m["update"]["in_trans"]
            and local_my_commit_tx["in_trans"] == ref_m["commit"]["in_trans"],
            f"MySQL ref in_trans transition diff ({path_key}): local={(local_my_begin_tx, local_my_upd_tx, local_my_commit_tx)} ref={(ref_m['begin'], ref_m['update'], ref_m['commit'])}",
        )
        h.check(
            local_my_upd_tx["affected_rows"] == ref_m["update"]["affected_rows"],
            f"MySQL ref affected_rows diff ({path_key}): local={local_my_upd_tx} ref={ref_m['update']}",
        )
        ref_col = (
            ref_m["writer_after_commit"]["column_meta"]
            if path_key == "com_query"
            else ref_m["writer_after_stmt"]["column_meta"]
        )
        for k in ("name", "type_code", "charset", "decimals"):
            h.check(
                local_my_col[k] == ref_col[k],
                f"MySQL {path_key} col {k} diff: local={local_my_col} ref={ref_col}",
            )
        diff["mysql"] = {
            "compared": True,
            "version": my_ref["version"],
            "core_match": True,
            "status_flags_transition": {
                "local": {
                    "begin": local_my_begin_tx["status_flags"],
                    "update": local_my_upd_tx["status_flags"],
                    "commit": local_my_commit_tx["status_flags"],
                },
                "ref": {
                    "begin": ref_m["begin"]["status_flags"],
                    "update": ref_m["update"]["status_flags"],
                    "commit": ref_m["commit"]["status_flags"],
                },
            },
            "column_metadata_deltas": {
                k: {"local": local_my_col[k], "ref": ref_col[k]}
                for k in ("length", "flags")
                if local_my_col[k] != ref_col[k]
            },
        }
    if pg_ref is not None:
        ref_b10 = pg_ref["v10"]["params_binary"]
        ref_b11 = pg_ref["v11"]["params_binary"]
        ref_s11 = pg_ref["v11"]["simple"]
        h.check(
            local_pg_before_bin["raw_hex"] == ref_b10["raw_hex"] == HEX_INT4_10,
            f"PG ref hex10 diff: local={local_pg_before_bin['raw_hex']} ref={ref_b10['raw_hex']}",
        )
        h.check(
            local_pg_after_bin["raw_hex"] == ref_b11["raw_hex"] == HEX_INT4_11,
            f"PG ref hex11 diff: local={local_pg_after_bin['raw_hex']} ref={ref_b11['raw_hex']}",
        )
        h.check(
            local_pg_after_simple["command"] == ref_s11["command"]
            and local_pg_after_simple["cmd_tuples"] == ref_s11["cmd_tuples"],
            f"PG ref simple command diff: local={local_pg_after_simple} ref={ref_s11}",
        )
        loc_f = local_pg_after_bin["field_meta"]
        ref_f = ref_b11["field_meta"]
        for k in ("name", "oid", "size", "format"):
            h.check(loc_f[k] == ref_f[k], f"PG ref field {k} diff: local={loc_f} ref={ref_f}")
        diff["pg"] = {
            "compared": True,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": h.reference_info.get("pg", {}).get("server_version_num") == "180006",
            "core_match": True,
            "binary_hex_before_after": [local_pg_before_bin["raw_hex"], local_pg_after_bin["raw_hex"]],
            "metadata_deltas": {
                k: {"local": loc_f[k], "ref": ref_f[k]}
                for k in ("mod", "table", "attribute")
                if loc_f[k] != ref_f[k]
            },
        }
    return diff


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_02_mysql_commit",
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
            pg = h.open_pg(dbname=db_d, extra_params=extra_params)
            mysql = h.open_mysql()
            in_mysql_tx = False
            try:
                h.configure_rc_isolation(pg, mysql)
                h.reset_business_rows(mysql, d_val=10, e_val=90)
                identity = _verify_mapping_and_identity(h, pg, mysql, mode_name)

                # Prepare a PG observer statement to verify re-Bind also sees fresh commits
                pg_sel_stmt = f"pg20_t2_sel_{mode_slug}"
                prep_pg_sel = h.pg_prepare(
                    pg, pg_sel_stmt, "SELECT v FROM public.t WHERE id = $1::int4", [OID_INT4]
                )
                h.check(prep_pg_sel["status"] == PGRES_COMMAND_OK, f"PG prepare sel: {prep_pg_sel}")
                desc_pg_sel = h.pg_describe_prepared(pg, pg_sel_stmt)
                h.check(
                    desc_pg_sel["status"] == PGRES_COMMAND_OK and len(desc_pg_sel["fields"]) == 1,
                    f"PG describe sel: {desc_pg_sel}",
                )
                pg_desc_field = pg_field_meta(desc_pg_sel)[0]
                h.check(
                    pg_desc_field["name"] == "v"
                    and pg_desc_field["oid"] == OID_INT4
                    and pg_desc_field["size"] == 4,
                    f"PG describe sel field: {pg_desc_field}",
                )

                # =============================================================
                # 1. MySQL COM_QUERY writer path
                # =============================================================
                q_cid = f"mysql_commit_com_query_{mode_name}"
                h.record_stage(q_cid, "init_and_mapping", "dual", identity, capability=CAPABILITY)

                beg_q = h.mysql_ok(mysql, "BEGIN")
                in_mysql_tx = True
                beg_q_tx = _assert_mysql_tx_flag(h, beg_q, True, f"{q_cid} BEGIN")
                upd_q = h.mysql_ok(mysql, f"UPDATE `{db_d}`.t SET v = 11 WHERE id = 1")
                h.check(upd_q["affected_rows"] == 1, f"{q_cid} UPDATE affected_rows: {upd_q}")
                upd_q_tx = _assert_mysql_tx_flag(h, upd_q, True, f"{q_cid} UPDATE")
                h.record_stage(
                    q_cid,
                    "begin_and_update",
                    "mysql",
                    {"begin": beg_q_tx, "update": upd_q_tx},
                    capability=CAPABILITY,
                )

                my_in_tx_val, my_in_tx_obs = _read_mysql_v(h, mysql, db_d)
                h.check(my_in_tx_val == 11 and my_in_tx_obs["in_trans"], f"{q_cid} MySQL in-tx: {my_in_tx_obs}")
                my_in_tx_ord = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_in_tx_ord["rows"] == [["1", "11"]], f"{q_cid} MySQL in-tx ord: {my_in_tx_ord}")

                # PG A in idle (I) issues fresh queries and re-Binds prepared statement; must see 10 / 0000000a
                pg_before_ord = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_before_ord["rows_text"] == [["1", "10"]], f"{q_cid} PG before ord: {pg_before_ord}")
                pg_before_s_val, pg_before_s_obs = _read_pg_v_simple(h, pg)
                pg_before_t_val, pg_before_t_obs = _read_pg_v_params(h, pg, result_format=0)
                pg_before_b_val, pg_before_b_obs = _read_pg_v_params(h, pg, result_format=1)
                pg_before_pb_val, pg_before_pb_obs = _read_pg_v_prepared(
                    h, pg, pg_sel_stmt, result_format=1, desc_field=pg_desc_field
                )
                h.check(pg_before_s_val == 10, f"{q_cid} PG before simple: {pg_before_s_obs}")
                h.check(pg_before_t_val == 10, f"{q_cid} PG before text: {pg_before_t_obs}")
                h.check(
                    pg_before_b_val == 10 and pg_before_b_obs["raw_hex"] == HEX_INT4_10,
                    f"{q_cid} PG before bin: {pg_before_b_obs}",
                )
                h.check(
                    pg_before_pb_val == 10 and pg_before_pb_obs["raw_hex"] == HEX_INT4_10,
                    f"{q_cid} PG before prep bin: {pg_before_pb_obs}",
                )
                h.record_stage(
                    q_cid,
                    "uncommitted_observe",
                    "dual",
                    {
                        "mysql_in_tx": my_in_tx_obs,
                        "mysql_in_tx_ordered": my_in_tx_ord,
                        "pg_before_ordered": pg_before_ord,
                        "pg_before_simple": pg_before_s_obs,
                        "pg_before_params_text": pg_before_t_obs,
                        "pg_before_params_binary": pg_before_b_obs,
                        "pg_before_prepared_binary": pg_before_pb_obs,
                    },
                    capability=CAPABILITY,
                )

                com_q = h.mysql_ok(mysql, "COMMIT")
                in_mysql_tx = False
                com_q_tx = _assert_mysql_tx_flag(h, com_q, False, f"{q_cid} COMMIT")

                pg_after_ord = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_after_ord["rows_text"] == [["1", "11"]], f"{q_cid} PG after ord: {pg_after_ord}")
                pg_after_s_val, pg_after_s_obs = _read_pg_v_simple(h, pg)
                pg_after_t_val, pg_after_t_obs = _read_pg_v_params(h, pg, result_format=0)
                pg_after_b_val, pg_after_b_obs = _read_pg_v_params(h, pg, result_format=1)
                pg_after_pt_val, pg_after_pt_obs = _read_pg_v_prepared(
                    h, pg, pg_sel_stmt, result_format=0, desc_field=pg_desc_field
                )
                pg_after_pb_val, pg_after_pb_obs = _read_pg_v_prepared(
                    h, pg, pg_sel_stmt, result_format=1, desc_field=pg_desc_field
                )
                my_after_val, my_after_obs = _read_mysql_v(h, mysql, db_d)
                my_after_ord = h.mysql_read_ordered_rows(mysql, db_d, "t")
                sentinel_ord = h.mysql_read_ordered_rows(mysql, db_e, "t")
                h.check(pg_after_s_val == 11, f"{q_cid} PG after simple: {pg_after_s_obs}")
                h.check(pg_after_t_val == 11, f"{q_cid} PG after text: {pg_after_t_obs}")
                h.check(
                    pg_after_b_val == 11 and pg_after_b_obs["raw_hex"] == HEX_INT4_11,
                    f"{q_cid} PG after bin: {pg_after_b_obs}",
                )
                h.check(pg_after_pt_val == 11, f"{q_cid} PG after prep text: {pg_after_pt_obs}")
                h.check(
                    pg_after_pb_val == 11 and pg_after_pb_obs["raw_hex"] == HEX_INT4_11,
                    f"{q_cid} PG after prep bin: {pg_after_pb_obs}",
                )
                h.check(my_after_val == 11 and not my_after_obs["in_trans"], f"{q_cid} MySQL after: {my_after_obs}")
                h.check(my_after_ord["rows"] == [["1", "11"]], f"{q_cid} MySQL after ord: {my_after_ord}")
                h.check(sentinel_ord["rows"] == [["1", "90"]], f"{q_cid} sentinel E.t: {sentinel_ord}")
                h.record_stage(
                    q_cid,
                    "commit_and_post_commit_observe",
                    "dual",
                    {
                        "commit": com_q_tx,
                        "pg_after_ordered": pg_after_ord,
                        "pg_after_simple": pg_after_s_obs,
                        "pg_after_params_text": pg_after_t_obs,
                        "pg_after_params_binary": pg_after_b_obs,
                        "pg_after_prepared_text": pg_after_pt_obs,
                        "pg_after_prepared_binary": pg_after_pb_obs,
                        "mysql_after": my_after_obs,
                        "mysql_after_ordered": my_after_ord,
                        "sentinel_e_ordered": sentinel_ord,
                    },
                    capability=CAPABILITY,
                )

                # Verify on independent fresh connections BEFORE restoring, then restore & re-verify
                q_indep_committed = _verify_independent_observers(h, expected_d=11, expected_e=90)
                h.reset_business_rows(mysql, d_val=10, e_val=90)
                q_indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.record_stage(
                    q_cid,
                    "independent_observer_and_restore",
                    "dual",
                    {"committed_snapshot": q_indep_committed, "restored_snapshot": q_indep_restored},
                    capability=CAPABILITY,
                )

                q_diff = _compare_with_references(
                    h,
                    "com_query",
                    pg_ref_results,
                    my_ref_results,
                    beg_q_tx,
                    upd_q_tx,
                    com_q_tx,
                    my_after_obs["column_meta"],
                    pg_before_b_obs,
                    pg_after_b_obs,
                    pg_after_s_obs,
                )

                h.record_case(
                    q_cid,
                    {
                        "identity": identity,
                        "pg_describe_select_field": pg_desc_field,
                        "mysql_begin_tx": beg_q_tx,
                        "mysql_update_tx": upd_q_tx,
                        "mysql_commit_tx": com_q_tx,
                        "mysql_in_tx": my_in_tx_obs,
                        "pg_before_commit_simple": pg_before_s_obs,
                        "pg_before_commit_ext_text": pg_before_t_obs,
                        "pg_before_commit_ext_binary": pg_before_b_obs,
                        "pg_before_commit_prepared_binary": pg_before_pb_obs,
                        "pg_after_commit_simple": pg_after_s_obs,
                        "pg_after_commit_ext_text": pg_after_t_obs,
                        "pg_after_commit_ext_binary": pg_after_b_obs,
                        "pg_after_commit_prepared_text": pg_after_pt_obs,
                        "pg_after_commit_prepared_binary": pg_after_pb_obs,
                        "binary_hex_before_after": [pg_before_b_obs["raw_hex"], pg_after_b_obs["raw_hex"]],
                        "mysql_after_commit": my_after_obs,
                        "sentinel_e": sentinel_ord,
                        "reference_diff": q_diff,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=both_refs_replayed,
                    exact_reference_replayed=both_refs_exact,
                )
                business_case_ids.append(q_cid)

                # =============================================================
                # 2. MySQL COM_STMT_PREPARE / COM_STMT_EXECUTE / COM_STMT_CLOSE writer path
                # =============================================================
                s_cid = f"mysql_commit_com_stmt_{mode_name}"
                upd_sql = f"UPDATE `{db_d}`.t SET v = ? WHERE id = ?"
                sel_sql = f"SELECT v FROM `{db_d}`.t WHERE id = ?"
                prep_upd = mysql.stmt_prepare(upd_sql)
                h.check(
                    bool(prep_upd["ok"]) and prep_upd["num_params"] == 2 and prep_upd["warnings"] == 0,
                    f"{s_cid} prep_upd: {prep_upd}",
                )
                prep_sel = mysql.stmt_prepare(sel_sql)
                h.check(
                    bool(prep_sel["ok"])
                    and prep_sel["num_params"] == 1
                    and prep_sel["num_columns"] == 1
                    and prep_sel["warnings"] == 0,
                    f"{s_cid} prep_sel: {prep_sel}",
                )
                try:
                    beg_s = h.mysql_ok(mysql, "BEGIN")
                    in_mysql_tx = True
                    beg_s_tx = _assert_mysql_tx_flag(h, beg_s, True, f"{s_cid} BEGIN")
                    exec_upd = mysql.stmt_execute(
                        prep_upd["stmt_id"],
                        [(MYSQL_TYPE_LONG, 11), (MYSQL_TYPE_LONG, 1)],
                    )
                    h.check(exec_upd["affected_rows"] == 1, f"{s_cid} stmt_execute upd: {exec_upd}")
                    upd_s_tx = _assert_mysql_tx_flag(h, exec_upd, True, f"{s_cid} COM_STMT_EXECUTE UPDATE")
                    h.record_stage(
                        s_cid,
                        "begin_and_update",
                        "mysql",
                        {
                            "stmt_id": prep_upd["stmt_id"],
                            "param_types": [MYSQL_TYPE_LONG, MYSQL_TYPE_LONG],
                            "param_values": [11, 1],
                            "begin": beg_s_tx,
                            "update": upd_s_tx,
                        },
                        capability=CAPABILITY,
                    )

                    my_stmt_in_tx_val, my_stmt_in_tx_obs = _read_mysql_v_stmt(
                        h, mysql, prep_sel["stmt_id"], sel_sql
                    )
                    h.check(
                        my_stmt_in_tx_val == 11 and my_stmt_in_tx_obs["in_trans"],
                        f"{s_cid} MySQL stmt in-tx: {my_stmt_in_tx_obs}",
                    )
                    my_stmt_in_tx_ord = h.mysql_read_ordered_rows(mysql, db_d, "t")
                    h.check(my_stmt_in_tx_ord["rows"] == [["1", "11"]], f"{s_cid} MySQL in-tx ord: {my_stmt_in_tx_ord}")

                    pg_stmt_before_ord = h.pg_read_ordered_rows(pg, "public.t")
                    h.check(pg_stmt_before_ord["rows_text"] == [["1", "10"]], f"{s_cid} PG before ord: {pg_stmt_before_ord}")
                    pg_stmt_before_s_val, pg_stmt_before_s_obs = _read_pg_v_simple(h, pg)
                    pg_stmt_before_t_val, pg_stmt_before_t_obs = _read_pg_v_params(
                        h, pg, result_format=0
                    )
                    pg_stmt_before_b_val, pg_stmt_before_b_obs = _read_pg_v_params(
                        h, pg, result_format=1
                    )
                    pg_stmt_before_pb_val, pg_stmt_before_pb_obs = _read_pg_v_prepared(
                        h, pg, pg_sel_stmt, result_format=1, desc_field=pg_desc_field
                    )
                    h.check(pg_stmt_before_s_val == 10, f"{s_cid} PG before simple: {pg_stmt_before_s_obs}")
                    h.check(pg_stmt_before_t_val == 10, f"{s_cid} PG before text: {pg_stmt_before_t_obs}")
                    h.check(
                        pg_stmt_before_b_val == 10 and pg_stmt_before_b_obs["raw_hex"] == HEX_INT4_10,
                        f"{s_cid} PG before bin: {pg_stmt_before_b_obs}",
                    )
                    h.check(
                        pg_stmt_before_pb_val == 10 and pg_stmt_before_pb_obs["raw_hex"] == HEX_INT4_10,
                        f"{s_cid} PG before prep bin: {pg_stmt_before_pb_obs}",
                    )
                    h.record_stage(
                        s_cid,
                        "uncommitted_observe",
                        "dual",
                        {
                            "mysql_stmt_in_tx": my_stmt_in_tx_obs,
                            "mysql_in_tx_ordered": my_stmt_in_tx_ord,
                            "pg_before_ordered": pg_stmt_before_ord,
                            "pg_before_simple": pg_stmt_before_s_obs,
                            "pg_before_params_text": pg_stmt_before_t_obs,
                            "pg_before_params_binary": pg_stmt_before_b_obs,
                            "pg_before_prepared_binary": pg_stmt_before_pb_obs,
                        },
                        capability=CAPABILITY,
                    )

                    com_s = h.mysql_ok(mysql, "COMMIT")
                    in_mysql_tx = False
                    com_s_tx = _assert_mysql_tx_flag(h, com_s, False, f"{s_cid} COMMIT")

                    pg_stmt_after_ord = h.pg_read_ordered_rows(pg, "public.t")
                    h.check(pg_stmt_after_ord["rows_text"] == [["1", "11"]], f"{s_cid} PG after ord: {pg_stmt_after_ord}")
                    pg_stmt_after_s_val, pg_stmt_after_s_obs = _read_pg_v_simple(h, pg)
                    pg_stmt_after_t_val, pg_stmt_after_t_obs = _read_pg_v_params(
                        h, pg, result_format=0
                    )
                    pg_stmt_after_b_val, pg_stmt_after_b_obs = _read_pg_v_params(
                        h, pg, result_format=1
                    )
                    pg_stmt_after_pt_val, pg_stmt_after_pt_obs = _read_pg_v_prepared(
                        h, pg, pg_sel_stmt, result_format=0, desc_field=pg_desc_field
                    )
                    pg_stmt_after_pb_val, pg_stmt_after_pb_obs = _read_pg_v_prepared(
                        h, pg, pg_sel_stmt, result_format=1, desc_field=pg_desc_field
                    )
                    my_stmt_after_val, my_stmt_after_obs = _read_mysql_v_stmt(
                        h, mysql, prep_sel["stmt_id"], sel_sql
                    )
                    my_q_after_val, my_q_after_obs = _read_mysql_v(h, mysql, db_d)
                    my_stmt_after_ord = h.mysql_read_ordered_rows(mysql, db_d, "t")
                    sentinel_stmt_ord = h.mysql_read_ordered_rows(mysql, db_e, "t")

                    h.check(pg_stmt_after_s_val == 11, f"{s_cid} PG after simple: {pg_stmt_after_s_obs}")
                    h.check(pg_stmt_after_t_val == 11, f"{s_cid} PG after text: {pg_stmt_after_t_obs}")
                    h.check(
                        pg_stmt_after_b_val == 11 and pg_stmt_after_b_obs["raw_hex"] == HEX_INT4_11,
                        f"{s_cid} PG after bin: {pg_stmt_after_b_obs}",
                    )
                    h.check(pg_stmt_after_pt_val == 11, f"{s_cid} PG after prep text: {pg_stmt_after_pt_obs}")
                    h.check(
                        pg_stmt_after_pb_val == 11 and pg_stmt_after_pb_obs["raw_hex"] == HEX_INT4_11,
                        f"{s_cid} PG after prep bin: {pg_stmt_after_pb_obs}",
                    )
                    h.check(
                        my_stmt_after_val == 11 and not my_stmt_after_obs["in_trans"],
                        f"{s_cid} MySQL stmt after: {my_stmt_after_obs}",
                    )
                    h.check(my_q_after_val == 11 and not my_q_after_obs["in_trans"], f"{s_cid} MySQL query after: {my_q_after_obs}")
                    h.check(my_stmt_after_ord["rows"] == [["1", "11"]], f"{s_cid} MySQL after ord: {my_stmt_after_ord}")
                    h.check(sentinel_stmt_ord["rows"] == [["1", "90"]], f"{s_cid} sentinel E.t: {sentinel_stmt_ord}")
                    h.record_stage(
                        s_cid,
                        "commit_and_post_commit_observe",
                        "dual",
                        {
                            "commit": com_s_tx,
                            "pg_after_ordered": pg_stmt_after_ord,
                            "pg_after_simple": pg_stmt_after_s_obs,
                            "pg_after_params_text": pg_stmt_after_t_obs,
                            "pg_after_params_binary": pg_stmt_after_b_obs,
                            "pg_after_prepared_text": pg_stmt_after_pt_obs,
                            "pg_after_prepared_binary": pg_stmt_after_pb_obs,
                            "mysql_stmt_after": my_stmt_after_obs,
                            "mysql_query_after": my_q_after_obs,
                            "mysql_after_ordered": my_stmt_after_ord,
                            "sentinel_e_ordered": sentinel_stmt_ord,
                        },
                        capability=CAPABILITY,
                    )

                    # Verify committed state on fresh independent connections BEFORE restoring
                    s_indep_committed = _verify_independent_observers(h, expected_d=11, expected_e=90)

                    # Rebind prepared statement inside explicit BEGIN..COMMIT to restore v = 10
                    beg_rst = h.mysql_ok(mysql, "BEGIN")
                    in_mysql_tx = True
                    _assert_mysql_tx_flag(h, beg_rst, True, f"{s_cid} restore BEGIN")
                    restore_exec = mysql.stmt_execute(
                        prep_upd["stmt_id"],
                        [(MYSQL_TYPE_LONG, 10), (MYSQL_TYPE_LONG, 1)],
                    )
                    h.check(restore_exec["affected_rows"] == 1, f"{s_cid} stmt restore: {restore_exec}")
                    _assert_mysql_tx_flag(h, restore_exec, True, f"{s_cid} stmt restore UPDATE")
                    com_rst = h.mysql_ok(mysql, "COMMIT")
                    in_mysql_tx = False
                    _assert_mysql_tx_flag(h, com_rst, False, f"{s_cid} restore COMMIT")
                finally:
                    if in_mysql_tx:
                        mysql.query("ROLLBACK")
                        in_mysql_tx = False
                    mysql.stmt_close(prep_upd["stmt_id"])
                    mysql.stmt_close(prep_sel["stmt_id"])

                h.check(bool(mysql.ping()["ok"]), f"{s_cid} MySQL ping failed after COM_STMT_CLOSE")
                s_indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.record_stage(
                    s_cid,
                    "independent_observer_and_restore",
                    "dual",
                    {"committed_snapshot": s_indep_committed, "restored_snapshot": s_indep_restored},
                    capability=CAPABILITY,
                )

                s_diff = _compare_with_references(
                    h,
                    "com_stmt",
                    pg_ref_results,
                    my_ref_results,
                    beg_s_tx,
                    upd_s_tx,
                    com_s_tx,
                    my_stmt_after_obs["column_meta"],
                    pg_stmt_before_b_obs,
                    pg_stmt_after_b_obs,
                    pg_stmt_after_s_obs,
                )

                h.record_case(
                    s_cid,
                    {
                        "mode": mode_name,
                        "prepare_update": {
                            "stmt_id": prep_upd["stmt_id"],
                            "num_params": prep_upd["num_params"],
                            "param_defs": prep_upd["param_defs"],
                        },
                        "prepare_select": {
                            "stmt_id": prep_sel["stmt_id"],
                            "num_params": prep_sel["num_params"],
                            "column_defs": prep_sel["column_defs"],
                        },
                        "mysql_begin_tx": beg_s_tx,
                        "mysql_update_tx": upd_s_tx,
                        "mysql_commit_tx": com_s_tx,
                        "mysql_stmt_in_tx": my_stmt_in_tx_obs,
                        "pg_before_commit_simple": pg_stmt_before_s_obs,
                        "pg_before_commit_ext_text": pg_stmt_before_t_obs,
                        "pg_before_commit_ext_binary": pg_stmt_before_b_obs,
                        "pg_before_commit_prepared_binary": pg_stmt_before_pb_obs,
                        "pg_after_commit_simple": pg_stmt_after_s_obs,
                        "pg_after_commit_ext_text": pg_stmt_after_t_obs,
                        "pg_after_commit_ext_binary": pg_stmt_after_b_obs,
                        "pg_after_commit_prepared_text": pg_stmt_after_pt_obs,
                        "pg_after_commit_prepared_binary": pg_stmt_after_pb_obs,
                        "binary_hex_before_after": [
                            pg_stmt_before_b_obs["raw_hex"],
                            pg_stmt_after_b_obs["raw_hex"],
                        ],
                        "mysql_stmt_after_commit": my_stmt_after_obs,
                        "mysql_query_after_commit": my_q_after_obs,
                        "sentinel_e": sentinel_stmt_ord,
                        "reference_diff": s_diff,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=both_refs_replayed,
                    exact_reference_replayed=both_refs_exact,
                )
                business_case_ids.append(s_cid)
            finally:
                if in_mysql_tx:
                    mysql.query("ROLLBACK")
                if h.pg_tx_status(pg) in ("T", "E"):
                    h.pg_exec(pg, "ROLLBACK")
                h.close_pg(pg)
                h.close_mysql(mysql)

        # Independent fresh connections verify clean baseline before fixture cleanup
        final_clean = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "mysql_commit_final_clean_state",
            final_clean,
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )


if __name__ == "__main__":
    main()
