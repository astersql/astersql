# Copyright 2026 AsterSQL.
"""Task 3 acceptance script: PostgreSQL rollback invisibility to MySQL on the same server."""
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

CAPABILITY = "SESSION-TXN.pg_rollback_to_mysql"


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
    sql = f"SELECT v FROM {table} WHERE id = 1"
    obs = h.pg_exec_ok(pg, sql)
    meta = _assert_pg_int4_field(h, obs, "v", 0)
    h.check(len(obs["rows_text"]) == 1 and len(obs["rows_text"][0]) == 1, f"PG rows: {obs}")
    val = int(obs["rows_text"][0][0])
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
    sql = f"SELECT v FROM {table} WHERE id = $1::int4"
    if result_format == 0:
        pvals: list[str | bytes | None] = ["1"]
        pfmts = [0]
    else:
        pvals = [struct.pack("!i", 1)]
        pfmts = [1]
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
    return val, {
        "sql": sql,
        "param_oid": OID_INT4,
        "param_format": pfmts[0],
        "result_format": result_format,
        "value": val,
        "raw_hex": obs["rows"][0][0],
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
        res = mysql.stmt_execute(prep["stmt_id"], [(MYSQL_TYPE_LONG, 1)])
        meta = _assert_mysql_int_col(h, res, "v")
        h.check(len(res["rows"]) == 1 and len(res["rows"][0]) == 1, f"MySQL stmt rows: {res}")
        val = int(res["rows"][0][0])
        return val, {
            "sql": sql,
            "stmt_id": prep["stmt_id"],
            "param_types": [MYSQL_TYPE_LONG],
            "param_values": [1],
            "value": val,
            "row_count": len(res["rows"]),
            "col_count": len(res["columns"]),
            "warnings": res["warnings"],
            "status_flags": res["status_flags"],
            "param_defs": prep["param_defs"],
            "column_meta": meta,
        }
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
    h: CoexistHarness, expected_d: int, expected_e: int
) -> dict[str, Any]:
    """Open fresh independent PG and MySQL connections to verify post-rollback/restored rows."""
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql()
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        pg_rows = h.pg_read_ordered_rows(pg_obs, "public.t")
        pg_cnt = h.pg_exec_ok(pg_obs, "SELECT COUNT(*) FROM public.t")
        my_d_rows = h.mysql_read_ordered_rows(my_obs, h.db_d, "t")
        my_d_prep_val, my_d_prep_obs = _read_mysql_v_prepared(h, my_obs, h.db_d, "t")
        my_e_rows = h.mysql_read_ordered_rows(my_obs, h.db_e, "t")
        h.check(
            pg_rows["rows_text"] == [["1", str(expected_d)]],
            f"independent PG observer mismatch: expected {expected_d}, got {pg_rows}",
        )
        h.check(pg_cnt["rows_text"] == [["1"]], f"independent PG row count mismatch: {pg_cnt}")
        h.check(
            h.pg_tx_status(pg_obs) == "I",
            f"independent PG observer tx_status: {h.pg_tx_status(pg_obs)}",
        )
        h.check(
            my_d_rows["rows"] == [["1", str(expected_d)]],
            f"independent MySQL D.t observer mismatch: expected {expected_d}, got {my_d_rows}",
        )
        h.check(
            my_d_prep_val == expected_d,
            f"independent MySQL D.t prepared observer mismatch: expected {expected_d}, got {my_d_prep_obs}",
        )
        h.check(
            my_e_rows["rows"] == [["1", str(expected_e)]],
            f"independent MySQL E.t sentinel mismatch: expected {expected_e}, got {my_e_rows}",
        )
        return {
            "pg_backend_pid": h.pq.backend_pid(pg_obs),
            "mysql_connection_id": my_obs.connection_id,
            "pg_tx_status": h.pg_tx_status(pg_obs),
            "pg_row_count": pg_cnt["rows_text"],
            "pg_d_ordered": pg_rows,
            "mysql_d_ordered": my_d_rows,
            "mysql_d_prepared": my_d_prep_obs,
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
                    "w_rb_upd",
                    "UPDATE public.t SET v = $1::int4 WHERE id = $2::int4",
                    [OID_INT4, OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_rb_upd"))
            wire.send_msg(
                b"P",
                build_parse(
                    "w_rb_sel",
                    "SELECT v FROM public.t WHERE id = $1::int4",
                    [OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_rb_sel"))
            wire.send_msg(b"C", build_close("S", "w_rb_upd"))
            wire.send_msg(b"C", build_close("S", "w_rb_sel"))
            wire.send_msg(b"S", b"")
            msgs = wire.read_until_ready()
            h.check(bool(msgs) and msgs[-1] == (b"Z", b"I"), f"wire describe Z: {msgs}")
            h.check(not any(tag == b"E" for tag, _ in msgs), f"wire describe error: {msgs}")

            param_descs = [parse_param_desc(body) for tag, body in msgs if tag == b"t"]
            row_descs = [parse_row_desc(body) for tag, body in msgs if tag == b"T"]
            no_data_count = sum(1 for tag, _ in msgs if tag == b"n")
            h.check(param_descs == [[OID_INT4, OID_INT4], [OID_INT4]], f"param_descs: {param_descs}")
            h.check(no_data_count >= 1, f"no_data_count: {no_data_count}")
            h.check(len(row_descs) == 1 and len(row_descs[0]) == 1, f"row_descs: {row_descs}")
            h.check(row_descs[0][0]["name"] == "v", f"row_desc name: {row_descs[0][0]}")
            h.check(row_descs[0][0]["oid"] == OID_INT4, f"row_desc oid: {row_descs[0][0]}")
            h.check(row_descs[0][0]["size"] == 4, f"row_desc size: {row_descs[0][0]}")

            h.record_case(
                f"pg_rollback_wire_describe_{label}",
                {
                    "protocol": label,
                    "upd_param_oids": param_descs[0],
                    "sel_param_oids": param_descs[1],
                    "sel_row_desc": row_descs[0],
                    "no_data_count": no_data_count,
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
    """Replay Simple, Extended Prepared, and Extended Binary PQexecParams rollback on real PG
    reference using TWO independent connections (writer A + observer B) and a dedicated table."""
    pg_ref_a = h.open_pg_reference()
    if pg_ref_a is None:
        return None, False
    pg_ref_b = h.open_pg_reference_extra()
    h.check(pg_ref_b is not None, "PG reference observer connection failed")

    ref_table = f"pg20_ref_t3_{h.server_pid}_{h.pg_port}"
    created = False
    results: dict[str, Any] = {"table": ref_table}
    try:
        for conn in (pg_ref_a, pg_ref_b):
            h.pg_exec_ok(
                conn,
                "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
            )
            iso = h.pg_exec_ok(conn, "SHOW transaction_isolation")["rows_text"][0][0]
            h.check(iso == "read committed", f"PG ref isolation mismatch: {iso}")

        h.pg_exec_ok(pg_ref_a, f"CREATE TABLE {ref_table} (id INT PRIMARY KEY, v INT)")
        created = True
        h.pg_exec_ok(pg_ref_a, f"INSERT INTO {ref_table} VALUES (1, 10)")

        # 1. Reference Simple rollback path
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        h.check(h.pg_tx_status(pg_ref_a) == "T", "PG ref simple BEGIN status")
        ref_upd = h.pg_exec_ok(pg_ref_a, f"UPDATE {ref_table} SET v = 12 WHERE id = 1")
        h.check(
            ref_upd["status"] == PGRES_COMMAND_OK
            and ref_upd["command"] == "UPDATE 1"
            and ref_upd["cmd_tuples"] == "1",
            f"PG ref simple upd: {ref_upd}",
        )
        a_in_tx, a_in_tx_obs = _read_pg_v_simple(h, pg_ref_a, ref_table)
        a_in_tx_bin, a_in_tx_bin_obs = _read_pg_v_params(h, pg_ref_a, result_format=1, table=ref_table)
        b_during, b_during_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(
            a_in_tx == 12
            and a_in_tx_bin == 12
            and a_in_tx_bin_obs["raw_hex"] == "0000000c"
            and b_during == 10,
            f"PG ref simple visibility: a={a_in_tx}, a_bin={a_in_tx_bin_obs}, b={b_during}",
        )
        ref_rb = h.pg_exec_ok(pg_ref_a, "ROLLBACK")
        h.check(
            ref_rb["status"] == PGRES_COMMAND_OK
            and ref_rb["command"] == "ROLLBACK"
            and h.pg_tx_status(pg_ref_a) == "I",
            f"PG ref simple rollback: {ref_rb}",
        )
        a_after, a_after_obs = _read_pg_v_simple(h, pg_ref_a, ref_table)
        b_after, b_after_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(a_after == 10 and b_after == 10, f"PG ref simple post-rollback: a={a_after}, b={b_after}")
        results["simple"] = {
            "update_command": ref_upd["command"],
            "update_tuples": ref_upd["cmd_tuples"],
            "rollback_command": ref_rb["command"],
            "writer_in_tx": a_in_tx_obs,
            "writer_in_tx_binary": a_in_tx_bin_obs,
            "observer_during_tx": b_during_obs,
            "writer_after_rollback": a_after_obs,
            "observer_after_rollback": b_after_obs,
        }

        # 2. Reference Extended Prepared rollback path
        upd_sql = f"UPDATE {ref_table} SET v = $1::int4 WHERE id = $2::int4"
        sel_sql = f"SELECT v FROM {ref_table} WHERE id = $1::int4"
        h.check(
            h.pg_prepare(pg_ref_a, "ref_rb_upd", upd_sql, [OID_INT4, OID_INT4])["status"] == PGRES_COMMAND_OK,
            "PG ref prepare upd",
        )
        desc_upd = h.pg_describe_prepared(pg_ref_a, "ref_rb_upd")
        h.check(desc_upd["status"] == PGRES_COMMAND_OK and desc_upd["fields"] == [], f"PG ref desc upd: {desc_upd}")
        h.check(
            h.pg_prepare(pg_ref_a, "ref_rb_sel", sel_sql, [OID_INT4])["status"] == PGRES_COMMAND_OK,
            "PG ref prepare sel",
        )
        desc_sel = h.pg_describe_prepared(pg_ref_a, "ref_rb_sel")
        h.check(desc_sel["status"] == PGRES_COMMAND_OK and len(desc_sel["fields"]) == 1, f"PG ref desc sel: {desc_sel}")
        ref_desc_field = pg_field_meta(desc_sel)[0]
        h.check(
            ref_desc_field["name"] == "v"
            and ref_desc_field["oid"] == OID_INT4
            and ref_desc_field["size"] == 4,
            f"PG ref desc field: {ref_desc_field}",
        )

        h.pg_exec_ok(pg_ref_a, "BEGIN")
        exec_upd = h.pg_exec_prepared(pg_ref_a, "ref_rb_upd", ["12", "1"], [0, 0], 0)
        h.check(
            exec_upd["status"] == PGRES_COMMAND_OK
            and exec_upd["command"] == "UPDATE 1"
            and exec_upd["cmd_tuples"] == "1",
            f"PG ref exec_upd: {exec_upd}",
        )
        sel_txt = h.pg_exec_prepared(pg_ref_a, "ref_rb_sel", ["1"], [0], 0)
        sel_txt_meta = _assert_pg_int4_field(h, sel_txt, "v", 0)
        sel_bin = h.pg_exec_prepared(pg_ref_a, "ref_rb_sel", [struct.pack("!i", 1)], [1], 1)
        sel_bin_meta = _assert_pg_int4_field(h, sel_bin, "v", 1)
        h.check(sel_txt["rows_text"] == [["12"]], f"PG ref sel_txt: {sel_txt}")
        h.check(sel_bin["rows"] == [["0000000c"]], f"PG ref sel_bin: {sel_bin}")
        b_ext_during, b_ext_during_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(b_ext_during == 10, f"PG ref ext during tx: {b_ext_during}")
        ref_ext_rb = h.pg_exec_ok(pg_ref_a, "ROLLBACK")
        h.check(
            ref_ext_rb["status"] == PGRES_COMMAND_OK
            and ref_ext_rb["command"] == "ROLLBACK"
            and h.pg_tx_status(pg_ref_a) == "I",
            f"PG ref ext rollback: {ref_ext_rb}",
        )
        sel_after_txt = h.pg_exec_prepared(pg_ref_a, "ref_rb_sel", ["1"], [0], 0)
        sel_after_bin = h.pg_exec_prepared(pg_ref_a, "ref_rb_sel", [struct.pack("!i", 1)], [1], 1)
        h.check(sel_after_txt["rows_text"] == [["10"]], f"PG ref sel_after_txt: {sel_after_txt}")
        h.check(sel_after_bin["rows"] == [["0000000a"]], f"PG ref sel_after_bin: {sel_after_bin}")
        b_ext_after, b_ext_after_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(b_ext_after == 10, f"PG ref ext after rollback: {b_ext_after}")
        results["extended_prepared"] = {
            "update_command": exec_upd["command"],
            "update_tuples": exec_upd["cmd_tuples"],
            "rollback_command": ref_ext_rb["command"],
            "describe_select_field": ref_desc_field,
            "in_tx_text_meta": sel_txt_meta,
            "in_tx_binary_meta": sel_bin_meta,
            "in_tx_binary_hex": sel_bin["rows"][0][0],
            "after_rollback_binary_hex": sel_after_bin["rows"][0][0],
            "observer_during_tx": b_ext_during_obs,
            "observer_after_rollback": b_ext_after_obs,
        }

        # 3. Reference Extended PQexecParams binary rollback path
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        bin_upd = h.pg_exec_params(
            pg_ref_a,
            upd_sql,
            param_types=[OID_INT4, OID_INT4],
            param_values=[struct.pack("!i", 12), struct.pack("!i", 1)],
            param_formats=[1, 1],
            result_format=0,
        )
        h.check(
            bin_upd["status"] == PGRES_COMMAND_OK
            and bin_upd["command"] == "UPDATE 1"
            and bin_upd["cmd_tuples"] == "1",
            f"PG ref bin_upd: {bin_upd}",
        )
        a_bin_val, a_bin_obs = _read_pg_v_params(h, pg_ref_a, result_format=1, table=ref_table)
        b_bin_during, b_bin_during_obs = _read_pg_v_params(h, pg_ref_b, result_format=0, table=ref_table)
        h.check(
            a_bin_val == 12
            and a_bin_obs["raw_hex"] == "0000000c"
            and b_bin_during == 10,
            f"PG ref bin visibility: a={a_bin_obs}, b={b_bin_during}",
        )
        ref_bin_rb = h.pg_exec_ok(pg_ref_a, "ROLLBACK")
        h.check(
            ref_bin_rb["status"] == PGRES_COMMAND_OK
            and ref_bin_rb["command"] == "ROLLBACK"
            and h.pg_tx_status(pg_ref_a) == "I",
            f"PG ref bin rollback: {ref_bin_rb}",
        )
        a_bin_after, a_bin_after_obs = _read_pg_v_params(h, pg_ref_a, result_format=1, table=ref_table)
        b_bin_after, b_bin_after_obs = _read_pg_v_params(h, pg_ref_b, result_format=1, table=ref_table)
        h.check(
            a_bin_after == 10
            and a_bin_after_obs["raw_hex"] == "0000000a"
            and b_bin_after == 10
            and b_bin_after_obs["raw_hex"] == "0000000a",
            f"PG ref bin after rollback: a={a_bin_after_obs}, b={b_bin_after_obs}",
        )
        results["extended_binary"] = {
            "update_command": bin_upd["command"],
            "update_tuples": bin_upd["cmd_tuples"],
            "rollback_command": ref_bin_rb["command"],
            "writer_in_tx_binary": a_bin_obs,
            "observer_during_tx": b_bin_during_obs,
            "writer_after_rollback_binary": a_bin_after_obs,
            "observer_after_rollback_binary": b_bin_after_obs,
        }

        exact_pg = h.mark_pg_reference_replayed("pg_rollback_pg_reference_replay")
        h.record_stage(
            "pg_rollback_reference",
            "pg_dual_conn_replay",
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
        for conn in (pg_ref_a, pg_ref_b):
            if conn is not None and h.pg_tx_status(conn) in ("T", "E"):
                h.pg_exec(conn, "ROLLBACK")
        if created:
            try:
                h.pg_exec_ok(pg_ref_a, f"DROP TABLE IF EXISTS {ref_table}")
                check_drop = h.pg_exec_ok(
                    pg_ref_a,
                    f"SELECT tablename FROM pg_tables WHERE tablename = '{ref_table}'",
                )
                if check_drop["rows_text"] != []:
                    h.cleanup_errors.append(f"pg_ref table not dropped: {ref_table}")
            except Exception as err:
                h.cleanup_errors.append(f"pg_ref cleanup failed: {err}")
        if pg_ref_b is not None:
            h.close_pg(pg_ref_b)
        h.close_pg(pg_ref_a)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay MySQL COM_QUERY and COM_STMT_PREPARE/EXECUTE reads and rollback isolation
    on real MySQL 8 reference using two independent connections and a dedicated database."""
    my_ref_a = h.open_mysql_reference()
    if my_ref_a is None:
        return None
    my_ref_b = h.open_mysql_reference_extra()
    h.check(my_ref_b is not None, "MySQL reference observer connection failed")

    ref_db = f"pg20_ref_t3_{h.server_pid}_{h.mysql_port}"
    created = False
    in_tx = False
    try:
        for conn in (my_ref_a, my_ref_b):
            h.mysql_ok(conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            h.mysql_ok(conn, "SET autocommit = 1")
            iso = h.mysql_ok(conn, "SELECT @@transaction_isolation, @@autocommit")
            h.check(iso["rows"] == [["READ-COMMITTED", "1"]], f"MySQL ref iso: {iso}")

        h.mysql_ok(my_ref_a, f"CREATE DATABASE `{ref_db}`")
        created = True
        h.mysql_ok(my_ref_a, f"CREATE TABLE `{ref_db}`.t (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref_a, f"INSERT INTO `{ref_db}`.t VALUES (1, 10)")

        v10, com_query_init = _read_mysql_v(h, my_ref_b, ref_db, "t")
        vp10, com_stmt_init = _read_mysql_v_prepared(h, my_ref_b, ref_db, "t")
        h.check(v10 == 10 and vp10 == 10, f"MySQL ref init read: {v10}, {vp10}")

        h.mysql_ok(my_ref_a, "BEGIN")
        in_tx = True
        upd = h.mysql_ok(my_ref_a, f"UPDATE `{ref_db}`.t SET v = 12 WHERE id = 1")
        h.check(upd["affected_rows"] == 1, f"MySQL ref upd: {upd}")
        a_in_tx, a_in_tx_obs = _read_mysql_v(h, my_ref_a, ref_db, "t")
        b_during_q, com_query_during = _read_mysql_v(h, my_ref_b, ref_db, "t")
        b_during_s, com_stmt_during = _read_mysql_v_prepared(h, my_ref_b, ref_db, "t")
        h.check(
            a_in_tx == 12 and b_during_q == 10 and b_during_s == 10,
            f"MySQL ref during tx: a={a_in_tx}, b_q={b_during_q}, b_s={b_during_s}",
        )

        h.mysql_ok(my_ref_a, "ROLLBACK")
        in_tx = False
        a_after, a_after_obs = _read_mysql_v(h, my_ref_a, ref_db, "t")
        b_after_q, com_query_after = _read_mysql_v(h, my_ref_b, ref_db, "t")
        b_after_s, com_stmt_after = _read_mysql_v_prepared(h, my_ref_b, ref_db, "t")
        h.check(
            a_after == 10 and b_after_q == 10 and b_after_s == 10,
            f"MySQL ref after rollback: a={a_after}, b_q={b_after_q}, b_s={b_after_s}",
        )

        h.mark_mysql_reference_replayed("pg_rollback_mysql_reference_replay")
        results = {
            "database": ref_db,
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "com_query_init": com_query_init,
            "com_stmt_init": com_stmt_init,
            "writer_in_tx": a_in_tx_obs,
            "observer_during_com_query": com_query_during,
            "observer_during_com_stmt": com_stmt_during,
            "writer_after_rollback": a_after_obs,
            "observer_after_com_query": com_query_after,
            "observer_after_com_stmt": com_stmt_after,
        }
        h.record_stage(
            "pg_rollback_reference",
            "mysql_dual_conn_replay",
            "mysql",
            results,
            capability=CAPABILITY,
        )
        return results
    finally:
        if in_tx:
            try:
                my_ref_a.query("ROLLBACK")
            except Exception:
                pass
        if created:
            try:
                h.mysql_ok(my_ref_a, f"DROP DATABASE IF EXISTS `{ref_db}`")
                chk = h.mysql_ok(
                    my_ref_a,
                    "SELECT SCHEMA_NAME FROM information_schema.schemata "
                    f"WHERE SCHEMA_NAME = '{ref_db}'",
                )
                if chk["rows"]:
                    h.cleanup_errors.append(f"mysql_ref db still exists: {ref_db}")
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref cleanup failed: {err}")
        if my_ref_b is not None:
            h.close_mysql(my_ref_b)
        h.close_mysql(my_ref_a)


def _compare_with_references(
    h: CoexistHarness,
    path_key: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    local_pg_update_cmd: str,
    local_pg_update_tuples: str,
    local_pg_rollback_cmd: str,
    local_pg_field: dict[str, Any],
    local_my_com_query_col: dict[str, Any],
    local_my_com_stmt_col: dict[str, Any],
) -> dict[str, Any]:
    diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
    if pg_ref is not None and path_key in pg_ref:
        ref_p = pg_ref[path_key]
        h.check(
            local_pg_update_cmd == ref_p["update_command"],
            f"PG ref update_command mismatch ({path_key}): local={local_pg_update_cmd} ref={ref_p['update_command']}",
        )
        h.check(
            local_pg_update_tuples == ref_p["update_tuples"],
            f"PG ref update_tuples mismatch ({path_key}): local={local_pg_update_tuples} ref={ref_p['update_tuples']}",
        )
        h.check(
            local_pg_rollback_cmd == ref_p["rollback_command"],
            f"PG ref rollback_command mismatch ({path_key}): local={local_pg_rollback_cmd} ref={ref_p['rollback_command']}",
        )
        ref_field = (
            ref_p["writer_in_tx"]["field_meta"]
            if path_key == "simple"
            else (
                ref_p["in_tx_text_meta"]
                if path_key == "extended_prepared"
                else ref_p["writer_in_tx_binary"]["field_meta"]
            )
        )
        h.check(local_pg_field["name"] == ref_field["name"], f"PG field name diff: {local_pg_field} vs {ref_field}")
        h.check(local_pg_field["oid"] == ref_field["oid"], f"PG field oid diff: {local_pg_field} vs {ref_field}")
        h.check(local_pg_field["size"] == ref_field["size"], f"PG field size diff: {local_pg_field} vs {ref_field}")
        h.check(local_pg_field["format"] == ref_field["format"], f"PG field fmt diff: {local_pg_field} vs {ref_field}")
        diff["pg"] = {
            "compared": True,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": h.reference_info.get("pg", {}).get("server_version_num") == "180006",
            "core_match": True,
            "metadata_deltas": {
                k: {"local": local_pg_field[k], "ref": ref_field[k]}
                for k in ("mod", "table", "attribute")
                if local_pg_field[k] != ref_field[k]
            },
        }
    if my_ref is not None:
        ref_q_col = my_ref["observer_after_com_query"]["column_meta"]
        ref_s_col = my_ref["observer_after_com_stmt"]["column_meta"]
        for label, loc, ref in (
            ("com_query", local_my_com_query_col, ref_q_col),
            ("com_stmt", local_my_com_stmt_col, ref_s_col),
        ):
            h.check(loc["name"] == ref["name"], f"MySQL {label} name diff: {loc} vs {ref}")
            h.check(loc["type_code"] == ref["type_code"], f"MySQL {label} type_code diff: {loc} vs {ref}")
            h.check(loc["charset"] == ref["charset"], f"MySQL {label} charset diff: {loc} vs {ref}")
            h.check(loc["decimals"] == ref["decimals"], f"MySQL {label} decimals diff: {loc} vs {ref}")
        diff["mysql"] = {
            "compared": True,
            "version": my_ref["version"],
            "core_match": True,
            "com_query_metadata_deltas": {
                k: {"local": local_my_com_query_col[k], "ref": ref_q_col[k]}
                for k in ("length", "flags")
                if local_my_com_query_col[k] != ref_q_col[k]
            },
            "com_stmt_metadata_deltas": {
                k: {"local": local_my_com_stmt_col[k], "ref": ref_s_col[k]}
                for k in ("length", "flags")
                if local_my_com_stmt_col[k] != ref_s_col[k]
            },
        }
    return diff


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_03_pg_rollback",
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
            try:
                h.configure_rc_isolation(pg, mysql)
                h.reset_business_rows(mysql, d_val=10, e_val=90)
                identity = _verify_mapping_and_identity(h, pg, mysql, mode_name)

                # =============================================================
                # 1. Simple Q rollback path
                # =============================================================
                simple_cid = f"pg_rollback_simple_{mode_name}"
                h.record_stage(simple_cid, "init_and_mapping", "dual", identity, capability=CAPABILITY)

                pg_init, _ = _read_pg_v_simple(h, pg)
                my_init, _ = _read_mysql_v(h, mysql, db_d)
                h.check(pg_init == 10 and my_init == 10, f"simple init mismatch: pg={pg_init}, my={my_init}")

                h.pg_exec_ok(pg, "BEGIN")
                h.check(h.pg_tx_status(pg) == "T", f"simple BEGIN tx_status: {h.pg_tx_status(pg)}")
                upd_obs = h.pg_exec_ok(pg, "UPDATE public.t SET v = 12 WHERE id = 1")
                h.check(upd_obs["status"] == PGRES_COMMAND_OK, f"simple UPDATE status: {upd_obs}")
                h.check(upd_obs["command"] == "UPDATE 1", f"simple UPDATE cmd: {upd_obs}")
                h.check(upd_obs["cmd_tuples"] == "1", f"simple UPDATE tuples: {upd_obs}")
                h.record_stage(
                    simple_cid,
                    "begin_and_update",
                    "pg",
                    {"command": upd_obs["command"], "cmd_tuples": upd_obs["cmd_tuples"], "tx_status": h.pg_tx_status(pg)},
                    capability=CAPABILITY,
                )

                pg_in_tx_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_in_tx_ordered["rows_text"] == [["1", "12"]], f"simple PG in-tx ordered: {pg_in_tx_ordered}")
                pg_in_tx_val, pg_in_tx_obs = _read_pg_v_simple(h, pg)
                h.check(pg_in_tx_val == 12, f"simple PG in-tx v: {pg_in_tx_obs}")
                pg_in_tx_bin_val, pg_in_tx_bin_obs = _read_pg_v_params(h, pg, result_format=1)
                h.check(
                    pg_in_tx_bin_val == 12 and pg_in_tx_bin_obs["raw_hex"] == "0000000c",
                    f"simple PG in-tx binary hex mismatch: {pg_in_tx_bin_obs}",
                )
                my_during_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_during_ordered["rows"] == [["1", "10"]], f"simple MySQL during ordered: {my_during_ordered}")
                my_during_val, my_during_obs = _read_mysql_v(h, mysql, db_d)
                my_during_prep_val, my_during_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                h.check(
                    my_during_val == 10 and my_during_prep_val == 10,
                    f"simple MySQL during tx mismatch: {my_during_obs}, {my_during_prep_obs}",
                )
                h.record_stage(
                    simple_cid,
                    "uncommitted_observe",
                    "dual",
                    {
                        "pg_in_tx_ordered": pg_in_tx_ordered,
                        "pg_in_tx": pg_in_tx_obs,
                        "pg_in_tx_binary": pg_in_tx_bin_obs,
                        "mysql_during_ordered": my_during_ordered,
                        "mysql_during_com_query": my_during_obs,
                        "mysql_during_com_stmt": my_during_prep_obs,
                    },
                    capability=CAPABILITY,
                )

                rb_obs = h.pg_exec_ok(pg, "ROLLBACK")
                h.check(rb_obs["status"] == PGRES_COMMAND_OK, f"simple ROLLBACK status: {rb_obs}")
                h.check(rb_obs["command"] == "ROLLBACK", f"simple ROLLBACK cmd: {rb_obs}")
                h.check(h.pg_tx_status(pg) == "I", f"simple post-ROLLBACK tx_status: {h.pg_tx_status(pg)}")

                pg_after_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_after_ordered["rows_text"] == [["1", "10"]], f"simple PG after ordered: {pg_after_ordered}")
                pg_after_val, pg_after_obs = _read_pg_v_simple(h, pg)
                h.check(pg_after_val == 10, f"simple PG after v: {pg_after_obs}")
                pg_after_bin_val, pg_after_bin_obs = _read_pg_v_params(h, pg, result_format=1)
                h.check(
                    pg_after_bin_val == 10 and pg_after_bin_obs["raw_hex"] == "0000000a",
                    f"simple PG after binary hex mismatch: {pg_after_bin_obs}",
                )
                my_after_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_after_ordered["rows"] == [["1", "10"]], f"simple MySQL after ordered: {my_after_ordered}")
                my_after_val, my_after_obs = _read_mysql_v(h, mysql, db_d)
                my_after_prep_val, my_after_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                sentinel_ordered = h.mysql_read_ordered_rows(mysql, db_e, "t")
                h.check(
                    my_after_val == 10
                    and my_after_prep_val == 10
                    and sentinel_ordered["rows"] == [["1", "90"]],
                    f"simple post-rollback mismatch: my={my_after_obs}, my_prep={my_after_prep_obs}, e={sentinel_ordered}",
                )
                h.record_stage(
                    simple_cid,
                    "rollback_and_post_rollback_observe",
                    "dual",
                    {
                        "rollback_command": rb_obs["command"],
                        "pg_after_ordered": pg_after_ordered,
                        "pg_after_binary": pg_after_bin_obs,
                        "mysql_after_ordered": my_after_ordered,
                        "mysql_after_com_query": my_after_obs,
                        "mysql_after_com_stmt": my_after_prep_obs,
                        "sentinel_e_ordered": sentinel_ordered,
                    },
                    capability=CAPABILITY,
                )

                # Verify original rolled-back state via independent fresh connections BEFORE any reset
                indep_rolled_back = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.reset_business_rows(mysql, d_val=10, e_val=90)
                indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.record_stage(
                    simple_cid,
                    "independent_observer_and_restore",
                    "dual",
                    {"rolled_back_snapshot": indep_rolled_back, "restored_snapshot": indep_restored},
                    capability=CAPABILITY,
                )

                simple_diff = _compare_with_references(
                    h,
                    "simple",
                    pg_ref_results,
                    my_ref_results,
                    upd_obs["command"],
                    upd_obs["cmd_tuples"],
                    rb_obs["command"],
                    pg_in_tx_obs["field_meta"],
                    my_after_obs["column_meta"],
                    my_after_prep_obs["column_meta"],
                )

                h.record_case(
                    simple_cid,
                    {
                        "identity": identity,
                        "update_cmd": upd_obs["command"],
                        "update_tuples": upd_obs["cmd_tuples"],
                        "rollback_cmd": rb_obs["command"],
                        "pg_in_tx": pg_in_tx_obs,
                        "pg_in_tx_binary": pg_in_tx_bin_obs,
                        "mysql_during_tx": my_during_obs,
                        "mysql_during_tx_prepared": my_during_prep_obs,
                        "pg_after_rollback": pg_after_obs,
                        "pg_after_rollback_binary": pg_after_bin_obs,
                        "mysql_after_rollback": my_after_obs,
                        "mysql_after_rollback_prepared": my_after_prep_obs,
                        "sentinel_e": sentinel_ordered,
                        "reference_diff": simple_diff,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=both_refs_replayed,
                    exact_reference_replayed=both_refs_exact,
                )
                business_case_ids.append(simple_cid)

                # =============================================================
                # 2. Parameterized Extended (PQprepare + PQdescribePrepared + PQexecPrepared) rollback
                # =============================================================
                ext_cid = f"pg_rollback_extended_prepared_{mode_name}"
                upd_stmt = f"pg20_t3_upd_{mode_slug}"
                sel_stmt = f"pg20_t3_sel_{mode_slug}"
                upd_sql = "UPDATE public.t SET v = $1::int4 WHERE id = $2::int4"
                sel_sql = "SELECT v FROM public.t WHERE id = $1::int4"

                prep_upd = h.pg_prepare(pg, upd_stmt, upd_sql, [OID_INT4, OID_INT4])
                h.check(prep_upd["status"] == PGRES_COMMAND_OK, f"prepare upd: {prep_upd}")
                desc_upd = h.pg_describe_prepared(pg, upd_stmt)
                h.check(
                    desc_upd["status"] == PGRES_COMMAND_OK and desc_upd["fields"] == [],
                    f"describe upd: {desc_upd}",
                )

                prep_sel = h.pg_prepare(pg, sel_stmt, sel_sql, [OID_INT4])
                h.check(prep_sel["status"] == PGRES_COMMAND_OK, f"prepare sel: {prep_sel}")
                desc_sel = h.pg_describe_prepared(pg, sel_stmt)
                h.check(
                    desc_sel["status"] == PGRES_COMMAND_OK and len(desc_sel["fields"]) == 1,
                    f"describe sel: {desc_sel}",
                )
                desc_sel_field = pg_field_meta(desc_sel)[0]
                h.check(
                    desc_sel_field["name"] == "v"
                    and desc_sel_field["oid"] == OID_INT4
                    and desc_sel_field["size"] == 4,
                    f"describe sel field: {desc_sel_field}",
                )

                h.pg_exec_ok(pg, "BEGIN")
                h.check(h.pg_tx_status(pg) == "T", f"ext BEGIN tx_status: {h.pg_tx_status(pg)}")
                ext_upd = h.pg_exec_prepared(pg, upd_stmt, ["12", "1"], [0, 0], 0)
                h.check(ext_upd["status"] == PGRES_COMMAND_OK, f"ext exec_upd: {ext_upd}")
                h.check(ext_upd["command"] == "UPDATE 1", f"ext exec_upd cmd: {ext_upd}")
                h.check(ext_upd["cmd_tuples"] == "1", f"ext exec_upd tuples: {ext_upd}")
                h.record_stage(
                    ext_cid,
                    "begin_and_update",
                    "pg",
                    {
                        "param_types": [OID_INT4, OID_INT4],
                        "param_formats": [0, 0],
                        "command": ext_upd["command"],
                        "cmd_tuples": ext_upd["cmd_tuples"],
                        "describe_select_field": desc_sel_field,
                        "tx_status": h.pg_tx_status(pg),
                    },
                    capability=CAPABILITY,
                )

                ext_sel_txt = h.pg_exec_prepared(pg, sel_stmt, ["1"], [0], 0)
                sel_txt_meta = _assert_pg_int4_field(h, ext_sel_txt, "v", 0)
                h.check(ext_sel_txt["rows_text"] == [["12"]], f"ext sel_txt: {ext_sel_txt}")
                for k in ("name", "oid", "size", "mod", "table", "attribute"):
                    h.check(
                        sel_txt_meta[k] == desc_sel_field[k],
                        f"ext text meta {k}: {sel_txt_meta} vs {desc_sel_field}",
                    )

                ext_sel_bin = h.pg_exec_prepared(pg, sel_stmt, [struct.pack("!i", 1)], [1], 1)
                sel_bin_meta = _assert_pg_int4_field(h, ext_sel_bin, "v", 1)
                h.check(ext_sel_bin["rows"] == [["0000000c"]], f"ext sel_bin: {ext_sel_bin}")
                for k in ("name", "oid", "size", "mod", "table", "attribute"):
                    h.check(
                        sel_bin_meta[k] == desc_sel_field[k],
                        f"ext bin meta {k}: {sel_bin_meta} vs {desc_sel_field}",
                    )

                pg_ext_in_tx_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_ext_in_tx_ordered["rows_text"] == [["1", "12"]], f"ext PG in-tx ordered: {pg_ext_in_tx_ordered}")
                my_ext_during_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_ext_during_ordered["rows"] == [["1", "10"]], f"ext MySQL during ordered: {my_ext_during_ordered}")
                my_ext_during_val, my_ext_during_obs = _read_mysql_v(h, mysql, db_d)
                my_ext_during_prep_val, my_ext_during_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                h.check(
                    my_ext_during_val == 10 and my_ext_during_prep_val == 10,
                    f"ext MySQL during tx: {my_ext_during_obs}, {my_ext_during_prep_obs}",
                )
                h.record_stage(
                    ext_cid,
                    "uncommitted_observe",
                    "dual",
                    {
                        "pg_in_tx_ordered": pg_ext_in_tx_ordered,
                        "in_tx_text_meta": sel_txt_meta,
                        "in_tx_binary_meta": sel_bin_meta,
                        "in_tx_binary_hex": ext_sel_bin["rows"][0][0],
                        "mysql_during_ordered": my_ext_during_ordered,
                        "mysql_during_com_query": my_ext_during_obs,
                        "mysql_during_com_stmt": my_ext_during_prep_obs,
                    },
                    capability=CAPABILITY,
                )

                ext_rb = h.pg_exec_ok(pg, "ROLLBACK")
                h.check(ext_rb["status"] == PGRES_COMMAND_OK, f"ext ROLLBACK status: {ext_rb}")
                h.check(ext_rb["command"] == "ROLLBACK", f"ext ROLLBACK cmd: {ext_rb}")
                h.check(h.pg_tx_status(pg) == "I", f"ext post-ROLLBACK tx_status: {h.pg_tx_status(pg)}")

                ext_after_txt = h.pg_exec_prepared(pg, sel_stmt, ["1"], [0], 0)
                _assert_pg_int4_field(h, ext_after_txt, "v", 0)
                h.check(ext_after_txt["rows_text"] == [["10"]], f"ext after txt: {ext_after_txt}")
                ext_after_bin = h.pg_exec_prepared(pg, sel_stmt, [struct.pack("!i", 1)], [1], 1)
                _assert_pg_int4_field(h, ext_after_bin, "v", 1)
                h.check(ext_after_bin["rows"] == [["0000000a"]], f"ext after bin: {ext_after_bin}")
                pg_ext_after_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_ext_after_ordered["rows_text"] == [["1", "10"]], f"ext PG after ordered: {pg_ext_after_ordered}")
                my_ext_after_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_ext_after_ordered["rows"] == [["1", "10"]], f"ext MySQL after ordered: {my_ext_after_ordered}")
                my_ext_after_val, my_ext_after_obs = _read_mysql_v(h, mysql, db_d)
                my_ext_after_prep_val, my_ext_after_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                sentinel_ext_ordered = h.mysql_read_ordered_rows(mysql, db_e, "t")
                h.check(
                    my_ext_after_val == 10
                    and my_ext_after_prep_val == 10
                    and sentinel_ext_ordered["rows"] == [["1", "90"]],
                    f"ext post-rollback mismatch: {my_ext_after_obs}, {my_ext_after_prep_obs}, {sentinel_ext_ordered}",
                )
                h.record_stage(
                    ext_cid,
                    "rollback_and_post_rollback_observe",
                    "dual",
                    {
                        "rollback_command": ext_rb["command"],
                        "after_rollback_binary_hex": ext_after_bin["rows"][0][0],
                        "pg_after_ordered": pg_ext_after_ordered,
                        "mysql_after_ordered": my_ext_after_ordered,
                        "mysql_after_com_query": my_ext_after_obs,
                        "mysql_after_com_stmt": my_ext_after_prep_obs,
                        "sentinel_e_ordered": sentinel_ext_ordered,
                    },
                    capability=CAPABILITY,
                )

                ext_indep_rolled_back = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.reset_business_rows(mysql, d_val=10, e_val=90)
                ext_indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.record_stage(
                    ext_cid,
                    "independent_observer_and_restore",
                    "dual",
                    {"rolled_back_snapshot": ext_indep_rolled_back, "restored_snapshot": ext_indep_restored},
                    capability=CAPABILITY,
                )

                ext_diff = _compare_with_references(
                    h,
                    "extended_prepared",
                    pg_ref_results,
                    my_ref_results,
                    ext_upd["command"],
                    ext_upd["cmd_tuples"],
                    ext_rb["command"],
                    sel_txt_meta,
                    my_ext_after_obs["column_meta"],
                    my_ext_after_prep_obs["column_meta"],
                )

                h.record_case(
                    ext_cid,
                    {
                        "mode": mode_name,
                        "update_cmd": ext_upd["command"],
                        "update_tuples": ext_upd["cmd_tuples"],
                        "rollback_cmd": ext_rb["command"],
                        "describe_select_field": desc_sel_field,
                        "in_tx_text_meta": sel_txt_meta,
                        "in_tx_binary_meta": sel_bin_meta,
                        "in_tx_binary_hex": ext_sel_bin["rows"][0][0],
                        "mysql_during_tx": my_ext_during_obs,
                        "mysql_during_tx_prepared": my_ext_during_prep_obs,
                        "after_rollback_binary_hex": ext_after_bin["rows"][0][0],
                        "mysql_after_rollback": my_ext_after_obs,
                        "mysql_after_rollback_prepared": my_ext_after_prep_obs,
                        "sentinel_e": sentinel_ext_ordered,
                        "reference_diff": ext_diff,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=both_refs_replayed,
                    exact_reference_replayed=both_refs_exact,
                )
                business_case_ids.append(ext_cid)

                # =============================================================
                # 3. Parameterized Extended (PQexecParams binary OID_INT4) rollback
                # =============================================================
                bin_cid = f"pg_rollback_extended_binary_{mode_name}"
                h.pg_exec_ok(pg, "BEGIN")
                h.check(h.pg_tx_status(pg) == "T", f"bin BEGIN tx_status: {h.pg_tx_status(pg)}")
                bin_upd = h.pg_exec_params(
                    pg,
                    upd_sql,
                    param_types=[OID_INT4, OID_INT4],
                    param_values=[struct.pack("!i", 12), struct.pack("!i", 1)],
                    param_formats=[1, 1],
                    result_format=0,
                )
                h.check(bin_upd["status"] == PGRES_COMMAND_OK, f"bin_upd status: {bin_upd}")
                h.check(bin_upd["command"] == "UPDATE 1", f"bin_upd cmd: {bin_upd}")
                h.check(bin_upd["cmd_tuples"] == "1", f"bin_upd tuples: {bin_upd}")
                h.record_stage(
                    bin_cid,
                    "begin_and_update",
                    "pg",
                    {
                        "param_types": [OID_INT4, OID_INT4],
                        "param_formats": [1, 1],
                        "command": bin_upd["command"],
                        "cmd_tuples": bin_upd["cmd_tuples"],
                        "tx_status": h.pg_tx_status(pg),
                    },
                    capability=CAPABILITY,
                )

                pg_bin_in_tx_val, pg_bin_in_tx_obs = _read_pg_v_params(h, pg, result_format=1)
                h.check(
                    pg_bin_in_tx_val == 12 and pg_bin_in_tx_obs["raw_hex"] == "0000000c",
                    f"bin PG in-tx v: {pg_bin_in_tx_obs}",
                )
                pg_txt_in_tx_val, pg_txt_in_tx_obs = _read_pg_v_params(h, pg, result_format=0)
                h.check(pg_txt_in_tx_val == 12, f"bin PG in-tx text v: {pg_txt_in_tx_obs}")
                pg_bin_in_tx_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_bin_in_tx_ordered["rows_text"] == [["1", "12"]], f"bin PG in-tx ordered: {pg_bin_in_tx_ordered}")
                my_bin_during_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_bin_during_ordered["rows"] == [["1", "10"]], f"bin MySQL during ordered: {my_bin_during_ordered}")
                my_bin_during_val, my_bin_during_obs = _read_mysql_v(h, mysql, db_d)
                my_bin_during_prep_val, my_bin_during_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                h.check(
                    my_bin_during_val == 10 and my_bin_during_prep_val == 10,
                    f"bin MySQL during tx: {my_bin_during_obs}, {my_bin_during_prep_obs}",
                )
                h.record_stage(
                    bin_cid,
                    "uncommitted_observe",
                    "dual",
                    {
                        "pg_in_tx_binary": pg_bin_in_tx_obs,
                        "pg_in_tx_text": pg_txt_in_tx_obs,
                        "pg_in_tx_ordered": pg_bin_in_tx_ordered,
                        "mysql_during_ordered": my_bin_during_ordered,
                        "mysql_during_com_query": my_bin_during_obs,
                        "mysql_during_com_stmt": my_bin_during_prep_obs,
                    },
                    capability=CAPABILITY,
                )

                bin_rb = h.pg_exec_ok(pg, "ROLLBACK")
                h.check(bin_rb["status"] == PGRES_COMMAND_OK, f"bin ROLLBACK status: {bin_rb}")
                h.check(bin_rb["command"] == "ROLLBACK", f"bin ROLLBACK cmd: {bin_rb}")
                h.check(h.pg_tx_status(pg) == "I", f"bin post-ROLLBACK tx_status: {h.pg_tx_status(pg)}")

                pg_bin_after_val, pg_bin_after_obs = _read_pg_v_params(h, pg, result_format=1)
                pg_txt_after_val, pg_txt_after_obs = _read_pg_v_params(h, pg, result_format=0)
                h.check(
                    pg_bin_after_val == 10
                    and pg_bin_after_obs["raw_hex"] == "0000000a"
                    and pg_txt_after_val == 10,
                    f"bin PG after values: {pg_bin_after_obs}, {pg_txt_after_obs}",
                )
                pg_bin_after_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_bin_after_ordered["rows_text"] == [["1", "10"]], f"bin PG after ordered: {pg_bin_after_ordered}")
                my_bin_after_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_bin_after_ordered["rows"] == [["1", "10"]], f"bin MySQL after ordered: {my_bin_after_ordered}")
                my_bin_after_val, my_bin_after_obs = _read_mysql_v(h, mysql, db_d)
                my_bin_after_prep_val, my_bin_after_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                sentinel_bin_ordered = h.mysql_read_ordered_rows(mysql, db_e, "t")
                h.check(
                    my_bin_after_val == 10
                    and my_bin_after_prep_val == 10
                    and sentinel_bin_ordered["rows"] == [["1", "90"]],
                    f"bin post-rollback mismatch: {my_bin_after_obs}, {my_bin_after_prep_obs}, {sentinel_bin_ordered}",
                )
                h.record_stage(
                    bin_cid,
                    "rollback_and_post_rollback_observe",
                    "dual",
                    {
                        "rollback_command": bin_rb["command"],
                        "pg_after_binary": pg_bin_after_obs,
                        "pg_after_text": pg_txt_after_obs,
                        "pg_after_ordered": pg_bin_after_ordered,
                        "mysql_after_ordered": my_bin_after_ordered,
                        "mysql_after_com_query": my_bin_after_obs,
                        "mysql_after_com_stmt": my_bin_after_prep_obs,
                        "sentinel_e_ordered": sentinel_bin_ordered,
                    },
                    capability=CAPABILITY,
                )

                bin_indep_rolled_back = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.reset_business_rows(mysql, d_val=10, e_val=90)
                bin_indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.record_stage(
                    bin_cid,
                    "independent_observer_and_restore",
                    "dual",
                    {"rolled_back_snapshot": bin_indep_rolled_back, "restored_snapshot": bin_indep_restored},
                    capability=CAPABILITY,
                )

                bin_diff = _compare_with_references(
                    h,
                    "extended_binary",
                    pg_ref_results,
                    my_ref_results,
                    bin_upd["command"],
                    bin_upd["cmd_tuples"],
                    bin_rb["command"],
                    pg_bin_in_tx_obs["field_meta"],
                    my_bin_after_obs["column_meta"],
                    my_bin_after_prep_obs["column_meta"],
                )

                h.record_case(
                    bin_cid,
                    {
                        "mode": mode_name,
                        "update_cmd": bin_upd["command"],
                        "update_tuples": bin_upd["cmd_tuples"],
                        "rollback_cmd": bin_rb["command"],
                        "pg_in_tx_binary": pg_bin_in_tx_obs,
                        "pg_in_tx_text": pg_txt_in_tx_obs,
                        "mysql_during_tx": my_bin_during_obs,
                        "mysql_during_tx_prepared": my_bin_during_prep_obs,
                        "pg_after_rollback_binary": pg_bin_after_obs,
                        "pg_after_rollback_text": pg_txt_after_obs,
                        "mysql_after_rollback": my_bin_after_obs,
                        "mysql_after_rollback_prepared": my_bin_after_prep_obs,
                        "sentinel_e": sentinel_bin_ordered,
                        "reference_diff": bin_diff,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=both_refs_replayed,
                    exact_reference_replayed=both_refs_exact,
                )
                business_case_ids.append(bin_cid)
            finally:
                if h.pg_tx_status(pg) in ("T", "E"):
                    h.pg_exec(pg, "ROLLBACK")
                h.close_pg(pg)
                h.close_mysql(mysql)

        # Independent fresh connections verify no uncommitted residue prior to fixture DROP
        final_clean = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "pg_rollback_independent_verify",
            final_clean,
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )


if __name__ == "__main__":
    main()
