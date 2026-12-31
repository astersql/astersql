# Copyright 2026 AsterSQL.
"""Task 4 acceptance script: MySQL rollback invisibility to PostgreSQL on the same server."""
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

CAPABILITY = "SESSION-TXN.mysql_rollback_invisibility_to_pg"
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


def _read_mysql_v(
    h: CoexistHarness, mysql: Any, db: str | None = None, table: str = "t"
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
    h: CoexistHarness, mysql: Any, stmt_id: int, sql: str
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
    h: CoexistHarness, mysql: Any, db: str | None = None, table: str = "t"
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
    h: CoexistHarness,
    expected_d: int,
    expected_e: int,
    *,
    also_mysql_prepared: bool = False,
) -> dict[str, Any]:
    """Open fresh independent PG and MySQL connections to verify committed/rolled-back rows."""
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
                    "w_sel_t4",
                    "SELECT v FROM public.t WHERE id = $1::int4",
                    [OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_sel_t4"))
            wire.send_msg(b"C", build_close("S", "w_sel_t4"))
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
                f"mysql_rollback_pg_wire_describe_{label}",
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
    on real PG reference with a dedicated table dropped and verified absent."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    ref_table = f"pg20_ref_t4_{h.server_pid}_{h.pg_port}"
    created = False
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

        simple_val, simple_obs = _read_pg_v_simple(h, pg_ref, ref_table)
        h.check(simple_val == 10, f"PG ref simple val: {simple_obs}")
        ordered_obs = h.pg_read_ordered_rows(pg_ref, ref_table)
        h.check(ordered_obs["rows_text"] == [["1", "10"]], f"PG ref ordered: {ordered_obs}")

        params_txt_val, params_txt_obs = _read_pg_v_params(h, pg_ref, 0, ref_table)
        params_bin_val, params_bin_obs = _read_pg_v_params(h, pg_ref, 1, ref_table)
        h.check(
            params_txt_val == 10 and params_bin_val == 10,
            f"PG ref params vals: {params_txt_obs}, {params_bin_obs}",
        )
        h.check(
            params_bin_obs["raw_hex"] == struct.pack("!i", 10).hex(),
            f"PG ref params binary hex: {params_bin_obs}",
        )

        sel_sql = f"SELECT v FROM {ref_table} WHERE id = $1::int4"
        h.check(
            h.pg_prepare(pg_ref, "ref_t4_sel", sel_sql, [OID_INT4])["status"] == PGRES_COMMAND_OK,
            "PG ref prepare sel failed",
        )
        desc_sel = h.pg_describe_prepared(pg_ref, "ref_t4_sel")
        h.check(
            desc_sel["status"] == PGRES_COMMAND_OK and len(desc_sel["fields"]) == 1,
            f"PG ref describe sel: {desc_sel}",
        )
        desc_field = pg_field_meta(desc_sel)[0]
        prep_txt_val, prep_txt_obs = _read_pg_v_prepared(h, pg_ref, "ref_t4_sel", desc_field, 0)
        prep_bin_val, prep_bin_obs = _read_pg_v_prepared(h, pg_ref, "ref_t4_sel", desc_field, 1)
        h.check(
            prep_txt_val == 10 and prep_bin_val == 10,
            f"PG ref prepared vals: {prep_txt_obs}, {prep_bin_obs}",
        )

        exact_pg = h.mark_pg_reference_replayed("mysql_rollback_pg_reference_replay")
        results = {
            "table": ref_table,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": exact_pg,
            "simple": simple_obs,
            "ordered": ordered_obs,
            "params_text": params_txt_obs,
            "params_binary": params_bin_obs,
            "describe_field": desc_field,
            "prepared_text": prep_txt_obs,
            "prepared_binary": prep_bin_obs,
        }
        h.record_stage(
            "mysql_rollback_reference",
            "pg_observer_protocol_replay",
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
    """Replay MySQL COM_QUERY and COM_STMT_PREPARE/EXECUTE rollback with a SEPARATE
    observer connection to calibrate transaction status flags, visibility, same-prepared
    re-execution after ROLLBACK, and reconnect verification after COM_STMT_CLOSE."""
    my_ref_m = h.open_mysql_reference()
    if my_ref_m is None:
        return None
    my_ref_obs = h.open_mysql_reference_extra()
    h.check(my_ref_obs is not None, "MySQL reference observer connection failed")
    h.check(
        my_ref_m.connection_id != my_ref_obs.connection_id,
        f"MySQL reference connections must be distinct: {my_ref_m.connection_id}",
    )

    ref_db = f"pg20_ref_t4_{h.server_pid}_{h.mysql_port}"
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

        # 1. Reference COM_QUERY rollback with separate observer connection
        q_begin = h.mysql_ok(my_ref_m, "BEGIN")
        in_tx = True
        h.check(_in_trans(q_begin) and q_begin["warnings"] == 0, f"MySQL ref q BEGIN: {q_begin}")
        q_upd = h.mysql_ok(my_ref_m, f"UPDATE `{ref_db}`.t SET v = 12 WHERE id = 1")
        h.check(
            q_upd["affected_rows"] == 1 and _in_trans(q_upd) and q_upd["warnings"] == 0,
            f"MySQL ref q UPDATE: {q_upd}",
        )
        q_m_in_tx_val, q_m_in_tx_obs = _read_mysql_v(h, my_ref_m, ref_db, "t")
        q_m_in_tx_ord = h.mysql_read_ordered_rows(my_ref_m, ref_db, "t")
        q_obs_during_val, q_obs_during_obs = _read_mysql_v(h, my_ref_obs, ref_db, "t")
        q_obs_during_ord = h.mysql_read_ordered_rows(my_ref_obs, ref_db, "t")
        h.check(
            q_m_in_tx_val == 12 and q_m_in_tx_obs["in_trans"] and q_m_in_tx_ord["rows"] == [["1", "12"]],
            f"MySQL ref q writer in-tx: {q_m_in_tx_obs}, {q_m_in_tx_ord}",
        )
        h.check(
            q_obs_during_val == 10
            and (not q_obs_during_obs["in_trans"])
            and q_obs_during_ord["rows"] == [["1", "10"]],
            f"MySQL ref q observer during tx: {q_obs_during_obs}, {q_obs_during_ord}",
        )

        q_rb = h.mysql_ok(my_ref_m, "ROLLBACK")
        in_tx = False
        h.check((not _in_trans(q_rb)) and q_rb["warnings"] == 0, f"MySQL ref q ROLLBACK: {q_rb}")
        q_m_after_val, q_m_after_obs = _read_mysql_v(h, my_ref_m, ref_db, "t")
        q_obs_after_val, q_obs_after_obs = _read_mysql_v(h, my_ref_obs, ref_db, "t")
        h.check(
            q_m_after_val == 10 and (not q_m_after_obs["in_trans"]),
            f"MySQL ref q writer after rb: {q_m_after_obs}",
        )
        h.check(
            q_obs_after_val == 10 and (not q_obs_after_obs["in_trans"]),
            f"MySQL ref q observer after rb: {q_obs_after_obs}",
        )

        # 2. Reference COM_STMT_PREPARE / EXECUTE rollback with separate observer + reconnect
        upd_sql = f"UPDATE `{ref_db}`.t SET v = ? WHERE id = ?"
        sel_sql = f"SELECT v FROM `{ref_db}`.t WHERE id = ?"
        prep_upd = my_ref_m.stmt_prepare(upd_sql)
        prep_sel = my_ref_m.stmt_prepare(sel_sql)
        obs_prep_sel = my_ref_obs.stmt_prepare(sel_sql)
        h.check(bool(prep_upd["ok"]) and prep_upd["num_params"] == 2, f"MySQL ref prep_upd: {prep_upd}")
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
                [(MYSQL_TYPE_LONG, 12), (MYSQL_TYPE_LONG, 1)],
            )
            h.check(
                bool(s_upd["ok"])
                and s_upd["affected_rows"] == 1
                and _in_trans(s_upd)
                and s_upd["warnings"] == 0,
                f"MySQL ref stmt UPDATE: {s_upd}",
            )
            s_m_in_tx_val, s_m_in_tx_obs = _read_mysql_v_stmt_once(
                h, my_ref_m, prep_sel["stmt_id"], sel_sql
            )
            s_obs_during_val, s_obs_during_obs = _read_mysql_v_stmt_once(
                h, my_ref_obs, obs_prep_sel["stmt_id"], sel_sql
            )
            h.check(
                s_m_in_tx_val == 12 and s_m_in_tx_obs["in_trans"],
                f"MySQL ref stmt writer in-tx: {s_m_in_tx_obs}",
            )
            h.check(
                s_obs_during_val == 10 and (not s_obs_during_obs["in_trans"]),
                f"MySQL ref stmt observer during tx: {s_obs_during_obs}",
            )

            s_rb = h.mysql_ok(my_ref_m, "ROLLBACK")
            in_tx = False
            h.check((not _in_trans(s_rb)) and s_rb["warnings"] == 0, f"MySQL ref stmt ROLLBACK: {s_rb}")

            # Re-execute the SAME prepared statement after ROLLBACK
            s_m_after_val, s_m_after_obs = _read_mysql_v_stmt_once(
                h, my_ref_m, prep_sel["stmt_id"], sel_sql
            )
            s_obs_after_val, s_obs_after_obs = _read_mysql_v_stmt_once(
                h, my_ref_obs, obs_prep_sel["stmt_id"], sel_sql
            )
            h.check(
                s_m_after_val == 10 and (not s_m_after_obs["in_trans"]),
                f"MySQL ref stmt writer after rb: {s_m_after_obs}",
            )
            h.check(
                s_obs_after_val == 10 and (not s_obs_after_obs["in_trans"]),
                f"MySQL ref stmt observer after rb: {s_obs_after_obs}",
            )
        finally:
            if in_tx:
                my_ref_m.query("ROLLBACK")
                in_tx = False
            my_ref_m.stmt_close(prep_upd["stmt_id"])
            my_ref_m.stmt_close(prep_sel["stmt_id"])
            my_ref_obs.stmt_close(obs_prep_sel["stmt_id"])

        h.check(bool(my_ref_m.ping()["ok"]), "MySQL ref ping after stmt_close")

        # Reconnect fresh reference connection to verify post-close state
        my_ref_reconn = h.open_mysql_reference_extra()
        h.check(my_ref_reconn is not None, "MySQL ref reconnect failed")
        try:
            h.mysql_ok(my_ref_reconn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            reconn_ord = h.mysql_read_ordered_rows(my_ref_reconn, ref_db, "t")
            h.check(reconn_ord["rows"] == [["1", "10"]], f"MySQL ref reconnect rows: {reconn_ord}")
        finally:
            h.close_mysql(my_ref_reconn)

        h.mark_mysql_reference_replayed("mysql_rollback_mysql_reference_replay")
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
                "writer_in_tx": q_m_in_tx_obs,
                "observer_during_tx": q_obs_during_obs,
                "rollback_status_flags": q_rb["status_flags"],
                "rollback_in_trans": _in_trans(q_rb),
                "writer_after_rollback": q_m_after_obs,
                "observer_after_rollback": q_obs_after_obs,
            },
            "com_stmt": {
                "upd_stmt_id": prep_upd["stmt_id"],
                "sel_stmt_id": prep_sel["stmt_id"],
                "begin_status_flags": s_begin["status_flags"],
                "begin_in_trans": _in_trans(s_begin),
                "update_affected_rows": s_upd["affected_rows"],
                "update_status_flags": s_upd["status_flags"],
                "update_in_trans": _in_trans(s_upd),
                "writer_in_tx": s_m_in_tx_obs,
                "observer_during_tx": s_obs_during_obs,
                "rollback_status_flags": s_rb["status_flags"],
                "rollback_in_trans": _in_trans(s_rb),
                "writer_after_rollback_same_stmt": s_m_after_obs,
                "observer_after_rollback": s_obs_after_obs,
                "reconnect_ordered": reconn_ord,
            },
        }
        h.record_stage(
            "mysql_rollback_reference",
            "mysql_dual_conn_rollback_replay",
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
    local_pg_simple_obs: dict[str, Any],
    local_pg_bin_obs: dict[str, Any],
    local_pg_prep_bin_obs: dict[str, Any],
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
            local_my_state["writer_in_tx_in_trans"] == ref_m["writer_in_tx"]["in_trans"],
            f"MySQL {path_key} writer_in_tx in_trans diff",
        )
        h.check(
            local_my_state["rollback_in_trans"] == ref_m["rollback_in_trans"],
            f"MySQL {path_key} ROLLBACK in_trans diff: local={local_my_state} ref={ref_m}",
        )
        ref_after = (
            ref_m["writer_after_rollback"]
            if path_key == "com_query"
            else ref_m["writer_after_rollback_same_stmt"]
        )
        h.check(
            local_my_state["writer_after_in_trans"] == ref_after["in_trans"],
            f"MySQL {path_key} writer_after in_trans diff",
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
            "tx_status_transition_match": True,
            "metadata_deltas": {
                k: {"local": local_my_col[k], "ref": ref_col[k]}
                for k in ("length", "flags")
                if local_my_col[k] != ref_col[k]
            },
        }

    if pg_ref is not None:
        pg_deltas: dict[str, Any] = {}
        for label, loc_obs, ref_obs in (
            ("simple", local_pg_simple_obs, pg_ref["simple"]),
            ("params_binary", local_pg_bin_obs, pg_ref["params_binary"]),
            ("prepared_binary", local_pg_prep_bin_obs, pg_ref["prepared_binary"]),
        ):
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
        diff["pg"] = {
            "compared": True,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": h.reference_info.get("pg", {}).get("server_version_num") == "180006",
            "core_match": True,
            "metadata_deltas": pg_deltas,
        }
    return diff


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_04_mysql_rollback",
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

                # Prepare PG observer statement once per connection for fresh Bind text/binary checks
                pg_sel_stmt = f"pg20_t4_sel_{mode_slug}"
                pg_sel_sql = "SELECT v FROM public.t WHERE id = $1::int4"
                pg_prep = h.pg_prepare(pg, pg_sel_stmt, pg_sel_sql, [OID_INT4])
                h.check(pg_prep["status"] == PGRES_COMMAND_OK, f"PG prepare sel: {pg_prep}")
                pg_desc = h.pg_describe_prepared(pg, pg_sel_stmt)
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

                # =============================================================
                # 1. MySQL COM_QUERY rollback path
                # =============================================================
                q_cid = f"mysql_rollback_com_query_{mode_name}"
                h.record_stage(q_cid, "init_and_mapping", "dual", identity, capability=CAPABILITY)

                q_begin = h.mysql_ok(mysql, "BEGIN")
                in_mysql_tx = True
                h.check(
                    _in_trans(q_begin) and q_begin["warnings"] == 0,
                    f"COM_QUERY BEGIN status: {q_begin}",
                )
                q_upd = h.mysql_ok(mysql, f"UPDATE `{db_d}`.t SET v = 12 WHERE id = 1")
                h.check(
                    q_upd["affected_rows"] == 1 and _in_trans(q_upd) and q_upd["warnings"] == 0,
                    f"COM_QUERY UPDATE: {q_upd}",
                )
                h.record_stage(
                    q_cid,
                    "begin_and_update",
                    "mysql",
                    {
                        "begin_status_flags": q_begin["status_flags"],
                        "begin_in_trans": _in_trans(q_begin),
                        "update_sql": q_upd["sql"],
                        "update_affected_rows": q_upd["affected_rows"],
                        "update_status_flags": q_upd["status_flags"],
                        "update_in_trans": _in_trans(q_upd),
                        "update_warnings": q_upd["warnings"],
                    },
                    capability=CAPABILITY,
                )

                # Writer M self-read MUST see 12 (proves write actually executed inside tx)
                my_in_tx_val, my_in_tx_obs = _read_mysql_v(h, mysql, db_d)
                my_in_tx_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_in_tx_val == 12 and my_in_tx_obs["in_trans"], f"COM_QUERY M in-tx: {my_in_tx_obs}")
                h.check(my_in_tx_ordered["rows"] == [["1", "12"]], f"COM_QUERY M in-tx ordered: {my_in_tx_ordered}")

                # PG observer A (idle I) executes fresh Simple Q, PQexecParams text/binary,
                # and fresh Bind PQexecPrepared text/binary — all MUST see 10
                pg_during_s_val, pg_during_s_obs = _read_pg_v_simple(h, pg)
                pg_during_t_val, pg_during_t_obs = _read_pg_v_params(h, pg, result_format=0)
                pg_during_b_val, pg_during_b_obs = _read_pg_v_params(h, pg, result_format=1)
                pg_during_pt_val, pg_during_pt_obs = _read_pg_v_prepared(
                    h, pg, pg_sel_stmt, pg_desc_field, 0
                )
                pg_during_pb_val, pg_during_pb_obs = _read_pg_v_prepared(
                    h, pg, pg_sel_stmt, pg_desc_field, 1
                )
                pg_during_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_during_s_val == 10, f"COM_QUERY PG simple during tx: {pg_during_s_obs}")
                h.check(pg_during_t_val == 10, f"COM_QUERY PG params text during tx: {pg_during_t_obs}")
                h.check(
                    pg_during_b_val == 10 and pg_during_b_obs["raw_hex"] == struct.pack("!i", 10).hex(),
                    f"COM_QUERY PG params bin during tx: {pg_during_b_obs}",
                )
                h.check(pg_during_pt_val == 10, f"COM_QUERY PG prep text during tx: {pg_during_pt_obs}")
                h.check(
                    pg_during_pb_val == 10 and pg_during_pb_obs["raw_hex"] == struct.pack("!i", 10).hex(),
                    f"COM_QUERY PG prep bin during tx: {pg_during_pb_obs}",
                )
                h.check(
                    pg_during_ordered["rows_text"] == [["1", "10"]],
                    f"COM_QUERY PG ordered during tx: {pg_during_ordered}",
                )
                h.record_stage(
                    q_cid,
                    "uncommitted_observe",
                    "dual",
                    {
                        "mysql_in_tx": my_in_tx_obs,
                        "mysql_in_tx_ordered": my_in_tx_ordered,
                        "pg_during_tx_simple": pg_during_s_obs,
                        "pg_during_tx_params_text": pg_during_t_obs,
                        "pg_during_tx_params_binary": pg_during_b_obs,
                        "pg_during_tx_prepared_text": pg_during_pt_obs,
                        "pg_during_tx_prepared_binary": pg_during_pb_obs,
                        "pg_during_tx_ordered": pg_during_ordered,
                    },
                    capability=CAPABILITY,
                )

                q_rb = h.mysql_ok(mysql, "ROLLBACK")
                in_mysql_tx = False
                h.check(
                    (not _in_trans(q_rb)) and q_rb["warnings"] == 0,
                    f"COM_QUERY ROLLBACK status: {q_rb}",
                )

                my_after_val, my_after_obs = _read_mysql_v(h, mysql, db_d)
                my_after_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                pg_after_s_val, pg_after_s_obs = _read_pg_v_simple(h, pg)
                pg_after_t_val, pg_after_t_obs = _read_pg_v_params(h, pg, result_format=0)
                pg_after_b_val, pg_after_b_obs = _read_pg_v_params(h, pg, result_format=1)
                pg_after_pt_val, pg_after_pt_obs = _read_pg_v_prepared(
                    h, pg, pg_sel_stmt, pg_desc_field, 0
                )
                pg_after_pb_val, pg_after_pb_obs = _read_pg_v_prepared(
                    h, pg, pg_sel_stmt, pg_desc_field, 1
                )
                pg_after_ordered = h.pg_read_ordered_rows(pg, "public.t")
                sentinel_ordered = h.mysql_read_ordered_rows(mysql, db_e, "t")

                h.check(
                    my_after_val == 10 and (not my_after_obs["in_trans"]),
                    f"COM_QUERY M after rb: {my_after_obs}",
                )
                h.check(my_after_ordered["rows"] == [["1", "10"]], f"COM_QUERY M after ordered: {my_after_ordered}")
                h.check(
                    pg_after_s_val == 10
                    and pg_after_t_val == 10
                    and pg_after_b_val == 10
                    and pg_after_pt_val == 10
                    and pg_after_pb_val == 10,
                    f"COM_QUERY PG after rb values mismatch",
                )
                h.check(pg_after_ordered["rows_text"] == [["1", "10"]], f"COM_QUERY PG after ordered: {pg_after_ordered}")
                h.check(sentinel_ordered["rows"] == [["1", "90"]], f"COM_QUERY sentinel E.t: {sentinel_ordered}")
                h.record_stage(
                    q_cid,
                    "rollback_and_post_rollback_observe",
                    "dual",
                    {
                        "rollback_status_flags": q_rb["status_flags"],
                        "rollback_in_trans": _in_trans(q_rb),
                        "mysql_after_rollback": my_after_obs,
                        "mysql_after_ordered": my_after_ordered,
                        "pg_after_simple": pg_after_s_obs,
                        "pg_after_params_text": pg_after_t_obs,
                        "pg_after_params_binary": pg_after_b_obs,
                        "pg_after_prepared_text": pg_after_pt_obs,
                        "pg_after_prepared_binary": pg_after_pb_obs,
                        "pg_after_ordered": pg_after_ordered,
                        "sentinel_e_ordered": sentinel_ordered,
                    },
                    capability=CAPABILITY,
                )

                # Independent observers verify rolled-back state BEFORE explicit baseline restore
                q_indep_rolled_back = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.reset_business_rows(mysql, d_val=10, e_val=90)
                q_indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.record_stage(
                    q_cid,
                    "independent_observer_and_restore",
                    "dual",
                    {
                        "rolled_back_snapshot": q_indep_rolled_back,
                        "restored_snapshot": q_indep_restored,
                    },
                    capability=CAPABILITY,
                )

                q_diff = _compare_with_references(
                    h,
                    "com_query",
                    pg_ref_results,
                    my_ref_results,
                    {
                        "begin_in_trans": _in_trans(q_begin),
                        "update_affected_rows": q_upd["affected_rows"],
                        "update_in_trans": _in_trans(q_upd),
                        "writer_in_tx_in_trans": my_in_tx_obs["in_trans"],
                        "rollback_in_trans": _in_trans(q_rb),
                        "writer_after_in_trans": my_after_obs["in_trans"],
                    },
                    my_after_obs["column_meta"],
                    pg_after_s_obs,
                    pg_after_b_obs,
                    pg_after_pb_obs,
                )

                h.record_case(
                    q_cid,
                    {
                        "identity": identity,
                        "begin_status_flags": q_begin["status_flags"],
                        "update_affected_rows": q_upd["affected_rows"],
                        "update_status_flags": q_upd["status_flags"],
                        "rollback_status_flags": q_rb["status_flags"],
                        "mysql_in_tx": my_in_tx_obs,
                        "pg_during_tx_simple": pg_during_s_obs,
                        "pg_during_tx_params_text": pg_during_t_obs,
                        "pg_during_tx_params_binary": pg_during_b_obs,
                        "pg_during_tx_prepared_text": pg_during_pt_obs,
                        "pg_during_tx_prepared_binary": pg_during_pb_obs,
                        "mysql_after_rollback": my_after_obs,
                        "pg_after_rollback_simple": pg_after_s_obs,
                        "pg_after_rollback_params_binary": pg_after_b_obs,
                        "pg_after_rollback_prepared_binary": pg_after_pb_obs,
                        "sentinel_e": sentinel_ordered,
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
                # 2. MySQL COM_STMT_PREPARE / COM_STMT_EXECUTE rollback path
                # =============================================================
                s_cid = f"mysql_rollback_com_stmt_{mode_name}"
                upd_sql = f"UPDATE `{db_d}`.t SET v = ? WHERE id = ?"
                sel_sql = f"SELECT v FROM `{db_d}`.t WHERE id = ?"
                prep_upd = mysql.stmt_prepare(upd_sql)
                h.check(
                    bool(prep_upd["ok"]) and prep_upd["num_params"] == 2 and prep_upd["warnings"] == 0,
                    f"COM_STMT prepare upd: {prep_upd}",
                )
                prep_sel = mysql.stmt_prepare(sel_sql)
                h.check(
                    bool(prep_sel["ok"])
                    and prep_sel["num_params"] == 1
                    and prep_sel["num_columns"] == 1
                    and prep_sel["warnings"] == 0,
                    f"COM_STMT prepare sel: {prep_sel}",
                )
                h.record_stage(
                    s_cid,
                    "init_and_prepare",
                    "dual",
                    {
                        "mode": mode_name,
                        "pg_describe_select_field": pg_desc_field,
                        "mysql_prepare_update": {
                            "sql": upd_sql,
                            "stmt_id": prep_upd["stmt_id"],
                            "num_params": prep_upd["num_params"],
                            "num_columns": prep_upd["num_columns"],
                            "param_defs": prep_upd["param_defs"],
                            "warnings": prep_upd["warnings"],
                        },
                        "mysql_prepare_select": {
                            "sql": sel_sql,
                            "stmt_id": prep_sel["stmt_id"],
                            "num_params": prep_sel["num_params"],
                            "num_columns": prep_sel["num_columns"],
                            "param_defs": prep_sel["param_defs"],
                            "column_defs": prep_sel["column_defs"],
                            "warnings": prep_sel["warnings"],
                        },
                    },
                    capability=CAPABILITY,
                )

                try:
                    s_begin = h.mysql_ok(mysql, "BEGIN")
                    in_mysql_tx = True
                    h.check(
                        _in_trans(s_begin) and s_begin["warnings"] == 0,
                        f"COM_STMT BEGIN status: {s_begin}",
                    )
                    exec_upd = mysql.stmt_execute(
                        prep_upd["stmt_id"],
                        [(MYSQL_TYPE_LONG, 12), (MYSQL_TYPE_LONG, 1)],
                    )
                    h.check(
                        bool(exec_upd["ok"])
                        and exec_upd["affected_rows"] == 1
                        and _in_trans(exec_upd)
                        and exec_upd["warnings"] == 0,
                        f"COM_STMT execute upd: {exec_upd}",
                    )
                    h.record_stage(
                        s_cid,
                        "begin_and_update",
                        "mysql",
                        {
                            "begin_status_flags": s_begin["status_flags"],
                            "begin_in_trans": _in_trans(s_begin),
                            "stmt_id": prep_upd["stmt_id"],
                            "param_types": [MYSQL_TYPE_LONG, MYSQL_TYPE_LONG],
                            "param_values": [12, 1],
                            "affected_rows": exec_upd["affected_rows"],
                            "status_flags": exec_upd["status_flags"],
                            "in_trans": _in_trans(exec_upd),
                            "warnings": exec_upd["warnings"],
                        },
                        capability=CAPABILITY,
                    )

                    # Both COM_STMT_EXECUTE and COM_QUERY MUST read 12 inside M's tx
                    my_stmt_in_tx_val, my_stmt_in_tx_obs = _read_mysql_v_stmt_once(
                        h, mysql, prep_sel["stmt_id"], sel_sql
                    )
                    my_q_in_tx_val, my_q_in_tx_obs = _read_mysql_v(h, mysql, db_d)
                    my_stmt_in_tx_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                    h.check(
                        my_stmt_in_tx_val == 12 and my_stmt_in_tx_obs["in_trans"],
                        f"COM_STMT M stmt in-tx: {my_stmt_in_tx_obs}",
                    )
                    h.check(
                        my_q_in_tx_val == 12 and my_q_in_tx_obs["in_trans"],
                        f"COM_STMT M query in-tx: {my_q_in_tx_obs}",
                    )
                    h.check(
                        my_stmt_in_tx_ordered["rows"] == [["1", "12"]],
                        f"COM_STMT M in-tx ordered: {my_stmt_in_tx_ordered}",
                    )

                    # PG A observes with Simple, PQexecParams text/binary, and fresh Bind prepared text/binary
                    pg_s_during_s_val, pg_s_during_s_obs = _read_pg_v_simple(h, pg)
                    pg_s_during_t_val, pg_s_during_t_obs = _read_pg_v_params(h, pg, result_format=0)
                    pg_s_during_b_val, pg_s_during_b_obs = _read_pg_v_params(h, pg, result_format=1)
                    pg_s_during_pt_val, pg_s_during_pt_obs = _read_pg_v_prepared(
                        h, pg, pg_sel_stmt, pg_desc_field, 0
                    )
                    pg_s_during_pb_val, pg_s_during_pb_obs = _read_pg_v_prepared(
                        h, pg, pg_sel_stmt, pg_desc_field, 1
                    )
                    pg_s_during_ordered = h.pg_read_ordered_rows(pg, "public.t")
                    h.check(
                        pg_s_during_s_val == 10
                        and pg_s_during_t_val == 10
                        and pg_s_during_b_val == 10
                        and pg_s_during_pt_val == 10
                        and pg_s_during_pb_val == 10,
                        "COM_STMT PG during tx values must all be 10",
                    )
                    h.check(
                        pg_s_during_ordered["rows_text"] == [["1", "10"]],
                        f"COM_STMT PG ordered during tx: {pg_s_during_ordered}",
                    )
                    h.record_stage(
                        s_cid,
                        "uncommitted_observe",
                        "dual",
                        {
                            "mysql_stmt_in_tx": my_stmt_in_tx_obs,
                            "mysql_query_in_tx": my_q_in_tx_obs,
                            "mysql_in_tx_ordered": my_stmt_in_tx_ordered,
                            "pg_during_tx_simple": pg_s_during_s_obs,
                            "pg_during_tx_params_text": pg_s_during_t_obs,
                            "pg_during_tx_params_binary": pg_s_during_b_obs,
                            "pg_during_tx_prepared_text": pg_s_during_pt_obs,
                            "pg_during_tx_prepared_binary": pg_s_during_pb_obs,
                            "pg_during_tx_ordered": pg_s_during_ordered,
                        },
                        capability=CAPABILITY,
                    )

                    s_rb = h.mysql_ok(mysql, "ROLLBACK")
                    in_mysql_tx = False
                    h.check(
                        (not _in_trans(s_rb)) and s_rb["warnings"] == 0,
                        f"COM_STMT ROLLBACK status: {s_rb}",
                    )

                    # Re-execute the SAME prepared SELECT object after ROLLBACK
                    my_stmt_after_val, my_stmt_after_obs = _read_mysql_v_stmt_once(
                        h, mysql, prep_sel["stmt_id"], sel_sql
                    )
                    my_q_after_val, my_q_after_obs = _read_mysql_v(h, mysql, db_d)
                    my_stmt_after_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                    pg_s_after_s_val, pg_s_after_s_obs = _read_pg_v_simple(h, pg)
                    pg_s_after_t_val, pg_s_after_t_obs = _read_pg_v_params(h, pg, result_format=0)
                    pg_s_after_b_val, pg_s_after_b_obs = _read_pg_v_params(h, pg, result_format=1)
                    pg_s_after_pt_val, pg_s_after_pt_obs = _read_pg_v_prepared(
                        h, pg, pg_sel_stmt, pg_desc_field, 0
                    )
                    pg_s_after_pb_val, pg_s_after_pb_obs = _read_pg_v_prepared(
                        h, pg, pg_sel_stmt, pg_desc_field, 1
                    )
                    pg_s_after_ordered = h.pg_read_ordered_rows(pg, "public.t")
                    sentinel_stmt_ordered = h.mysql_read_ordered_rows(mysql, db_e, "t")

                    h.check(
                        my_stmt_after_val == 10 and (not my_stmt_after_obs["in_trans"]),
                        f"COM_STMT M same-stmt after rb: {my_stmt_after_obs}",
                    )
                    h.check(
                        my_q_after_val == 10 and (not my_q_after_obs["in_trans"]),
                        f"COM_STMT M query after rb: {my_q_after_obs}",
                    )
                    h.check(
                        my_stmt_after_ordered["rows"] == [["1", "10"]],
                        f"COM_STMT M ordered after rb: {my_stmt_after_ordered}",
                    )
                    h.check(
                        pg_s_after_s_val == 10
                        and pg_s_after_t_val == 10
                        and pg_s_after_b_val == 10
                        and pg_s_after_pt_val == 10
                        and pg_s_after_pb_val == 10,
                        "COM_STMT PG after rb values must all be 10",
                    )
                    h.check(
                        pg_s_after_ordered["rows_text"] == [["1", "10"]],
                        f"COM_STMT PG ordered after rb: {pg_s_after_ordered}",
                    )
                    h.check(
                        sentinel_stmt_ordered["rows"] == [["1", "90"]],
                        f"COM_STMT sentinel E.t: {sentinel_stmt_ordered}",
                    )
                    h.record_stage(
                        s_cid,
                        "rollback_and_post_rollback_observe",
                        "dual",
                        {
                            "rollback_status_flags": s_rb["status_flags"],
                            "rollback_in_trans": _in_trans(s_rb),
                            "mysql_stmt_after_same_object": my_stmt_after_obs,
                            "mysql_query_after": my_q_after_obs,
                            "mysql_after_ordered": my_stmt_after_ordered,
                            "pg_after_simple": pg_s_after_s_obs,
                            "pg_after_params_text": pg_s_after_t_obs,
                            "pg_after_params_binary": pg_s_after_b_obs,
                            "pg_after_prepared_text": pg_s_after_pt_obs,
                            "pg_after_prepared_binary": pg_s_after_pb_obs,
                            "pg_after_ordered": pg_s_after_ordered,
                            "sentinel_e_ordered": sentinel_stmt_ordered,
                        },
                        capability=CAPABILITY,
                    )
                finally:
                    if in_mysql_tx:
                        mysql.query("ROLLBACK")
                        in_mysql_tx = False
                    mysql.stmt_close(prep_upd["stmt_id"])
                    mysql.stmt_close(prep_sel["stmt_id"])

                ping_res = mysql.ping()
                h.check(bool(ping_res["ok"]), f"MySQL ping failed after COM_STMT_CLOSE: {ping_res}")

                # Close statements, reconnect fresh independent PG/MySQL connections to verify
                # rolled-back rows before restoring baseline
                s_reconn_rolled_back = _verify_independent_observers(
                    h, expected_d=10, expected_e=90, also_mysql_prepared=True
                )
                h.reset_business_rows(mysql, d_val=10, e_val=90)
                s_reconn_restored = _verify_independent_observers(
                    h, expected_d=10, expected_e=90, also_mysql_prepared=True
                )
                h.record_stage(
                    s_cid,
                    "close_stmt_and_reconnect_verify",
                    "dual",
                    {
                        "closed_stmt_ids": [prep_upd["stmt_id"], prep_sel["stmt_id"]],
                        "ping_ok": ping_res["ok"],
                        "reconnect_rolled_back_snapshot": s_reconn_rolled_back,
                        "reconnect_restored_snapshot": s_reconn_restored,
                    },
                    capability=CAPABILITY,
                )

                s_diff = _compare_with_references(
                    h,
                    "com_stmt",
                    pg_ref_results,
                    my_ref_results,
                    {
                        "begin_in_trans": _in_trans(s_begin),
                        "update_affected_rows": exec_upd["affected_rows"],
                        "update_in_trans": _in_trans(exec_upd),
                        "writer_in_tx_in_trans": my_stmt_in_tx_obs["in_trans"],
                        "rollback_in_trans": _in_trans(s_rb),
                        "writer_after_in_trans": my_stmt_after_obs["in_trans"],
                    },
                    my_stmt_after_obs["column_meta"],
                    pg_s_after_s_obs,
                    pg_s_after_b_obs,
                    pg_s_after_pb_obs,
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
                            "num_columns": prep_sel["num_columns"],
                            "param_defs": prep_sel["param_defs"],
                            "column_defs": prep_sel["column_defs"],
                        },
                        "begin_status_flags": s_begin["status_flags"],
                        "update_affected_rows": exec_upd["affected_rows"],
                        "update_status_flags": exec_upd["status_flags"],
                        "rollback_status_flags": s_rb["status_flags"],
                        "mysql_stmt_in_tx": my_stmt_in_tx_obs,
                        "mysql_query_in_tx": my_q_in_tx_obs,
                        "pg_during_tx_simple": pg_s_during_s_obs,
                        "pg_during_tx_params_text": pg_s_during_t_obs,
                        "pg_during_tx_params_binary": pg_s_during_b_obs,
                        "pg_during_tx_prepared_text": pg_s_during_pt_obs,
                        "pg_during_tx_prepared_binary": pg_s_during_pb_obs,
                        "mysql_stmt_after_rollback_same_object": my_stmt_after_obs,
                        "mysql_query_after_rollback": my_q_after_obs,
                        "pg_after_rollback_simple": pg_s_after_s_obs,
                        "pg_after_rollback_params_text": pg_s_after_t_obs,
                        "pg_after_rollback_params_binary": pg_s_after_b_obs,
                        "pg_after_rollback_prepared_text": pg_s_after_pt_obs,
                        "pg_after_rollback_prepared_binary": pg_s_after_pb_obs,
                        "sentinel_e": sentinel_stmt_ordered,
                        "reconnect_verify": s_reconn_rolled_back,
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

        # Independent fresh connections verify clean baseline prior to fixture DROP
        final_clean = _verify_independent_observers(
            h, expected_d=10, expected_e=90, also_mysql_prepared=True
        )
        h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "mysql_rollback_final_clean_state",
            final_clean,
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )


if __name__ == "__main__":
    main()
