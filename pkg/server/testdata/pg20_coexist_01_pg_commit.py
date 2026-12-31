# Copyright 2026 AsterSQL.
"""Task 1 acceptance script: PostgreSQL commit visibility to MySQL on the same server."""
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

CAPABILITY = "SESSION-TXN.pg_commit_to_mysql"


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
    """Open fresh independent PG and MySQL connections to verify committed/restored rows."""
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql()
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        pg_rows = h.pg_read_ordered_rows(pg_obs, "public.t")
        my_d_rows = h.mysql_read_ordered_rows(my_obs, h.db_d, "t")
        my_e_rows = h.mysql_read_ordered_rows(my_obs, h.db_e, "t")
        h.check(
            pg_rows["rows_text"] == [["1", str(expected_d)]],
            f"independent PG observer mismatch: expected {expected_d}, got {pg_rows}",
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
                    "w_upd",
                    "UPDATE public.t SET v = $1::int4 WHERE id = $2::int4",
                    [OID_INT4, OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_upd"))
            wire.send_msg(
                b"P",
                build_parse(
                    "w_sel",
                    "SELECT v FROM public.t WHERE id = $1::int4",
                    [OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_sel"))
            wire.send_msg(b"C", build_close("S", "w_upd"))
            wire.send_msg(b"C", build_close("S", "w_sel"))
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
                f"pg_commit_wire_describe_{label}",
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
    """Replay Simple, Extended Prepared, and Extended Binary PQexecParams on real PG reference
    using TWO independent connections (writer A + observer B) and a dedicated table."""
    pg_ref_a = h.open_pg_reference()
    if pg_ref_a is None:
        return None, False
    pg_ref_b = h.open_pg_reference_extra()
    h.check(pg_ref_b is not None, "PG reference observer connection failed")

    ref_table = f"pg20_ref_t1_{h.server_pid}_{h.pg_port}"
    created = False
    ref_cleanup_verified = False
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

        # 1. Reference Simple path
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        h.check(h.pg_tx_status(pg_ref_a) == "T", "PG ref simple BEGIN status")
        ref_upd = h.pg_exec_ok(pg_ref_a, f"UPDATE {ref_table} SET v = 11 WHERE id = 1")
        h.check(ref_upd["status"] == PGRES_COMMAND_OK and ref_upd["cmd_tuples"] == "1", f"PG ref upd: {ref_upd}")
        a_in_tx, a_in_tx_obs = _read_pg_v_simple(h, pg_ref_a, ref_table)
        b_before, b_before_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(a_in_tx == 11 and b_before == 10, f"PG ref simple visibility: a={a_in_tx}, b={b_before}")
        ref_commit = h.pg_exec_ok(pg_ref_a, "COMMIT")
        h.check(ref_commit["status"] == PGRES_COMMAND_OK and h.pg_tx_status(pg_ref_a) == "I", f"PG ref commit: {ref_commit}")
        a_after, a_after_obs = _read_pg_v_simple(h, pg_ref_a, ref_table)
        b_after, b_after_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(a_after == 11 and b_after == 11, f"PG ref simple post-commit: a={a_after}, b={b_after}")
        h.pg_exec_ok(pg_ref_a, f"UPDATE {ref_table} SET v = 10 WHERE id = 1")
        results["simple"] = {
            "update_command": ref_upd["command"],
            "update_tuples": ref_upd["cmd_tuples"],
            "commit_command": ref_commit["command"],
            "writer_in_tx": a_in_tx_obs,
            "observer_before_commit": b_before_obs,
            "writer_after_commit": a_after_obs,
            "observer_after_commit": b_after_obs,
        }

        # 2. Reference Extended Prepared path
        upd_sql = f"UPDATE {ref_table} SET v = $1::int4 WHERE id = $2::int4"
        sel_sql = f"SELECT v FROM {ref_table} WHERE id = $1::int4"
        h.check(
            h.pg_prepare(pg_ref_a, "ref_upd", upd_sql, [OID_INT4, OID_INT4])["status"] == PGRES_COMMAND_OK,
            "PG ref prepare upd",
        )
        desc_upd = h.pg_describe_prepared(pg_ref_a, "ref_upd")
        h.check(desc_upd["status"] == PGRES_COMMAND_OK and desc_upd["fields"] == [], f"PG ref desc upd: {desc_upd}")
        h.check(
            h.pg_prepare(pg_ref_a, "ref_sel", sel_sql, [OID_INT4])["status"] == PGRES_COMMAND_OK,
            "PG ref prepare sel",
        )
        desc_sel = h.pg_describe_prepared(pg_ref_a, "ref_sel")
        h.check(desc_sel["status"] == PGRES_COMMAND_OK and len(desc_sel["fields"]) == 1, f"PG ref desc sel: {desc_sel}")
        ref_desc_field = pg_field_meta(desc_sel)[0]
        h.check(
            ref_desc_field["name"] == "v"
            and ref_desc_field["oid"] == OID_INT4
            and ref_desc_field["size"] == 4,
            f"PG ref desc field: {ref_desc_field}",
        )

        h.pg_exec_ok(pg_ref_a, "BEGIN")
        exec_upd = h.pg_exec_prepared(pg_ref_a, "ref_upd", ["11", "1"], [0, 0], 0)
        h.check(exec_upd["status"] == PGRES_COMMAND_OK and exec_upd["cmd_tuples"] == "1", f"PG ref exec_upd: {exec_upd}")
        sel_txt = h.pg_exec_prepared(pg_ref_a, "ref_sel", ["1"], [0], 0)
        sel_txt_meta = _assert_pg_int4_field(h, sel_txt, "v", 0)
        sel_bin = h.pg_exec_prepared(pg_ref_a, "ref_sel", [struct.pack("!i", 1)], [1], 1)
        sel_bin_meta = _assert_pg_int4_field(h, sel_bin, "v", 1)
        h.check(sel_txt["rows_text"] == [["11"]], f"PG ref sel_txt: {sel_txt}")
        h.check(sel_bin["rows"] == [[struct.pack("!i", 11).hex()]], f"PG ref sel_bin: {sel_bin}")
        b_ext_before, b_ext_before_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(b_ext_before == 10, f"PG ref ext before commit: {b_ext_before}")
        h.pg_exec_ok(pg_ref_a, "COMMIT")
        b_ext_after, b_ext_after_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(b_ext_after == 11, f"PG ref ext after commit: {b_ext_after}")
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        rebind = h.pg_exec_prepared(pg_ref_a, "ref_upd", ["10", "1"], [0, 0], 0)
        h.check(rebind["status"] == PGRES_COMMAND_OK and rebind["cmd_tuples"] == "1", f"PG ref rebind: {rebind}")
        h.pg_exec_ok(pg_ref_a, "COMMIT")
        results["extended_prepared"] = {
            "update_command": exec_upd["command"],
            "update_tuples": exec_upd["cmd_tuples"],
            "describe_select_field": ref_desc_field,
            "in_tx_text_meta": sel_txt_meta,
            "in_tx_binary_meta": sel_bin_meta,
            "in_tx_binary_hex": sel_bin["rows"][0][0],
            "observer_before_commit": b_ext_before_obs,
            "observer_after_commit": b_ext_after_obs,
        }

        # 3. Reference Extended PQexecParams binary path
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        bin_upd = h.pg_exec_params(
            pg_ref_a,
            upd_sql,
            param_types=[OID_INT4, OID_INT4],
            param_values=[struct.pack("!i", 11), struct.pack("!i", 1)],
            param_formats=[1, 1],
            result_format=0,
        )
        h.check(bin_upd["status"] == PGRES_COMMAND_OK and bin_upd["cmd_tuples"] == "1", f"PG ref bin_upd: {bin_upd}")
        a_bin_val, a_bin_obs = _read_pg_v_params(h, pg_ref_a, result_format=1, table=ref_table)
        b_bin_before, b_bin_before_obs = _read_pg_v_params(h, pg_ref_b, result_format=0, table=ref_table)
        h.check(a_bin_val == 11 and b_bin_before == 10, f"PG ref bin visibility: a={a_bin_val}, b={b_bin_before}")
        h.pg_exec_ok(pg_ref_a, "COMMIT")
        b_bin_after, b_bin_after_obs = _read_pg_v_params(h, pg_ref_b, result_format=1, table=ref_table)
        h.check(b_bin_after == 11, f"PG ref bin after commit: {b_bin_after}")
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        bin_restore = h.pg_exec_params(
            pg_ref_a,
            upd_sql,
            param_types=[OID_INT4, OID_INT4],
            param_values=[struct.pack("!i", 10), struct.pack("!i", 1)],
            param_formats=[1, 1],
            result_format=0,
        )
        h.check(bin_restore["status"] == PGRES_COMMAND_OK and bin_restore["cmd_tuples"] == "1", f"PG ref bin restore: {bin_restore}")
        h.pg_exec_ok(pg_ref_a, "COMMIT")
        results["extended_exec_params_binary"] = {
            "update_command": bin_upd["command"],
            "update_tuples": bin_upd["cmd_tuples"],
            "writer_in_tx_binary": a_bin_obs,
            "observer_before_commit": b_bin_before_obs,
            "observer_after_commit_binary": b_bin_after_obs,
        }

        exact_pg = h.mark_pg_reference_replayed("pg_commit_pg_reference_replay")
        h.record_stage(
            "pg_commit_reference",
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
                ref_cleanup_verified = check_drop["rows_text"] == []
                if not ref_cleanup_verified:
                    h.cleanup_errors.append(f"pg_ref table not dropped: {ref_table}")
            except Exception as err:
                h.cleanup_errors.append(f"pg_ref cleanup failed: {err}")
        if pg_ref_b is not None:
            h.close_pg(pg_ref_b)
        h.close_pg(pg_ref_a)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay MySQL COM_QUERY and COM_STMT_PREPARE/EXECUTE reads on real MySQL 8 reference
    using a dedicated database dropped and verified absent in finally."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None
    ref_db = f"pg20_ref_t1_{h.server_pid}_{h.mysql_port}"
    created = False
    try:
        h.mysql_ok(my_ref, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.mysql_ok(my_ref, "SET autocommit = 1")
        iso = h.mysql_ok(my_ref, "SELECT @@transaction_isolation, @@autocommit")
        h.check(iso["rows"] == [["READ-COMMITTED", "1"]], f"MySQL ref iso: {iso}")

        h.mysql_ok(my_ref, f"CREATE DATABASE `{ref_db}`")
        created = True
        h.mysql_ok(my_ref, f"CREATE TABLE `{ref_db}`.t (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref, f"INSERT INTO `{ref_db}`.t VALUES (1, 10)")

        v10, com_query_10 = _read_mysql_v(h, my_ref, ref_db, "t")
        vp10, com_stmt_10 = _read_mysql_v_prepared(h, my_ref, ref_db, "t")
        h.check(v10 == 10 and vp10 == 10, f"MySQL ref init read: {v10}, {vp10}")

        upd = h.mysql_ok(my_ref, f"UPDATE `{ref_db}`.t SET v = 11 WHERE id = 1")
        h.check(upd["affected_rows"] == 1, f"MySQL ref upd: {upd}")
        v11, com_query_11 = _read_mysql_v(h, my_ref, ref_db, "t")
        vp11, com_stmt_11 = _read_mysql_v_prepared(h, my_ref, ref_db, "t")
        h.check(v11 == 11 and vp11 == 11, f"MySQL ref post-update read: {v11}, {vp11}")

        h.mark_mysql_reference_replayed("pg_commit_mysql_reference_replay")
        results = {
            "database": ref_db,
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "com_query_10": com_query_10,
            "com_stmt_10": com_stmt_10,
            "com_query_11": com_query_11,
            "com_stmt_11": com_stmt_11,
        }
        h.record_stage(
            "pg_commit_reference",
            "mysql_read_protocol_replay",
            "mysql",
            results,
            capability=CAPABILITY,
        )
        return results
    finally:
        if created:
            try:
                h.mysql_ok(my_ref, f"DROP DATABASE IF EXISTS `{ref_db}`")
                chk = h.mysql_ok(
                    my_ref,
                    "SELECT SCHEMA_NAME FROM information_schema.schemata "
                    f"WHERE SCHEMA_NAME = '{ref_db}'",
                )
                if chk["rows"]:
                    h.cleanup_errors.append(f"mysql_ref db still exists: {ref_db}")
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref cleanup failed: {err}")
        h.close_mysql(my_ref)


def _compare_with_references(
    h: CoexistHarness,
    path_key: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    local_pg_update_cmd: str,
    local_pg_update_tuples: str,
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
        ref_q_col = my_ref["com_query_11"]["column_meta"]
        ref_s_col = my_ref["com_stmt_11"]["column_meta"]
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
        "pg20_01_pg_commit",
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
                # 1. Simple Q path
                # =============================================================
                simple_cid = f"pg_commit_simple_{mode_name}"
                h.record_stage(simple_cid, "init_and_mapping", "dual", identity, capability=CAPABILITY)

                h.pg_exec_ok(pg, "BEGIN")
                h.check(h.pg_tx_status(pg) == "T", f"simple BEGIN tx_status: {h.pg_tx_status(pg)}")
                upd_obs = h.pg_exec_ok(pg, "UPDATE public.t SET v = 11 WHERE id = 1")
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
                h.check(pg_in_tx_ordered["rows_text"] == [["1", "11"]], f"simple PG in-tx ordered: {pg_in_tx_ordered}")
                pg_in_tx_val, pg_in_tx_obs = _read_pg_v_simple(h, pg)
                h.check(pg_in_tx_val == 11, f"simple PG in-tx v: {pg_in_tx_obs}")
                my_before_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_before_ordered["rows"] == [["1", "10"]], f"simple MySQL before ordered: {my_before_ordered}")
                my_before_val, my_before_obs = _read_mysql_v(h, mysql, db_d)
                h.check(my_before_val == 10, f"simple MySQL before v: {my_before_obs}")
                my_before_prep_val, my_before_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                h.check(my_before_prep_val == 10, f"simple MySQL before prep v: {my_before_prep_obs}")
                h.record_stage(
                    simple_cid,
                    "uncommitted_observe",
                    "dual",
                    {
                        "pg_in_tx_ordered": pg_in_tx_ordered,
                        "pg_in_tx": pg_in_tx_obs,
                        "mysql_before_ordered": my_before_ordered,
                        "mysql_before_com_query": my_before_obs,
                        "mysql_before_com_stmt": my_before_prep_obs,
                    },
                    capability=CAPABILITY,
                )

                commit_obs = h.pg_exec_ok(pg, "COMMIT")
                h.check(commit_obs["status"] == PGRES_COMMAND_OK, f"simple COMMIT status: {commit_obs}")
                h.check(commit_obs["command"] == "COMMIT", f"simple COMMIT cmd: {commit_obs}")
                h.check(h.pg_tx_status(pg) == "I", f"simple post-COMMIT tx_status: {h.pg_tx_status(pg)}")

                pg_after_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_after_ordered["rows_text"] == [["1", "11"]], f"simple PG after ordered: {pg_after_ordered}")
                pg_after_val, pg_after_obs = _read_pg_v_simple(h, pg)
                h.check(pg_after_val == 11, f"simple PG after v: {pg_after_obs}")
                my_after_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_after_ordered["rows"] == [["1", "11"]], f"simple MySQL after ordered: {my_after_ordered}")
                my_after_val, my_after_obs = _read_mysql_v(h, mysql, db_d)
                h.check(my_after_val == 11, f"simple MySQL after v: {my_after_obs}")
                my_after_prep_val, my_after_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                h.check(my_after_prep_val == 11, f"simple MySQL after prep v: {my_after_prep_obs}")
                sentinel_ordered = h.mysql_read_ordered_rows(mysql, db_e, "t")
                h.check(sentinel_ordered["rows"] == [["1", "90"]], f"simple sentinel E.t: {sentinel_ordered}")
                h.record_stage(
                    simple_cid,
                    "commit_and_post_commit_observe",
                    "dual",
                    {
                        "commit_command": commit_obs["command"],
                        "pg_after_ordered": pg_after_ordered,
                        "mysql_after_ordered": my_after_ordered,
                        "mysql_after_com_query": my_after_obs,
                        "mysql_after_com_stmt": my_after_prep_obs,
                        "sentinel_e_ordered": sentinel_ordered,
                    },
                    capability=CAPABILITY,
                )

                indep_committed = _verify_independent_observers(h, expected_d=11, expected_e=90)
                h.reset_business_rows(mysql, d_val=10, e_val=90)
                indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.record_stage(
                    simple_cid,
                    "independent_observer_and_restore",
                    "dual",
                    {"committed_snapshot": indep_committed, "restored_snapshot": indep_restored},
                    capability=CAPABILITY,
                )

                simple_diff = _compare_with_references(
                    h,
                    "simple",
                    pg_ref_results,
                    my_ref_results,
                    upd_obs["command"],
                    upd_obs["cmd_tuples"],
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
                        "pg_in_tx": pg_in_tx_obs,
                        "mysql_before_commit": my_before_obs,
                        "mysql_before_commit_prepared": my_before_prep_obs,
                        "pg_after_commit": pg_after_obs,
                        "mysql_after_commit": my_after_obs,
                        "mysql_after_commit_prepared": my_after_prep_obs,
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
                # 2. Parameterized Extended path: PQprepare + PQdescribePrepared + PQexecPrepared
                # =============================================================
                ext_cid = f"pg_commit_extended_prepared_{mode_name}"
                upd_stmt = f"pg20_t1_upd_{mode_slug}"
                sel_stmt = f"pg20_t1_sel_{mode_slug}"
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
                exec_upd = h.pg_exec_prepared(pg, upd_stmt, ["11", "1"], [0, 0], 0)
                h.check(exec_upd["status"] == PGRES_COMMAND_OK, f"ext exec_upd: {exec_upd}")
                h.check(exec_upd["command"] == "UPDATE 1", f"ext exec_upd cmd: {exec_upd}")
                h.check(exec_upd["cmd_tuples"] == "1", f"ext exec_upd tuples: {exec_upd}")
                h.record_stage(
                    ext_cid,
                    "begin_and_update",
                    "pg",
                    {
                        "param_types": [OID_INT4, OID_INT4],
                        "param_formats": [0, 0],
                        "command": exec_upd["command"],
                        "cmd_tuples": exec_upd["cmd_tuples"],
                        "describe_select_field": desc_sel_field,
                        "tx_status": h.pg_tx_status(pg),
                    },
                    capability=CAPABILITY,
                )

                exec_sel_txt = h.pg_exec_prepared(pg, sel_stmt, ["1"], [0], 0)
                sel_txt_meta = _assert_pg_int4_field(h, exec_sel_txt, "v", 0)
                h.check(exec_sel_txt["rows_text"] == [["11"]], f"ext sel_txt: {exec_sel_txt}")
                for k in ("name", "oid", "size", "mod", "table", "attribute"):
                    h.check(
                        sel_txt_meta[k] == desc_sel_field[k],
                        f"ext text meta {k}: {sel_txt_meta} vs {desc_sel_field}",
                    )

                exec_sel_bin = h.pg_exec_prepared(pg, sel_stmt, [struct.pack("!i", 1)], [1], 1)
                sel_bin_meta = _assert_pg_int4_field(h, exec_sel_bin, "v", 1)
                h.check(
                    exec_sel_bin["rows"] == [[struct.pack("!i", 11).hex()]],
                    f"ext sel_bin: {exec_sel_bin}",
                )
                for k in ("name", "oid", "size", "mod", "table", "attribute"):
                    h.check(
                        sel_bin_meta[k] == desc_sel_field[k],
                        f"ext bin meta {k}: {sel_bin_meta} vs {desc_sel_field}",
                    )

                pg_ext_in_tx_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_ext_in_tx_ordered["rows_text"] == [["1", "11"]], f"ext PG in-tx ordered: {pg_ext_in_tx_ordered}")
                my_before_ext_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_before_ext_ordered["rows"] == [["1", "10"]], f"ext MySQL before ordered: {my_before_ext_ordered}")
                my_before_ext_val, my_before_ext_obs = _read_mysql_v(h, mysql, db_d)
                h.check(my_before_ext_val == 10, f"ext MySQL before v: {my_before_ext_obs}")
                my_before_ext_prep_val, my_before_ext_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                h.check(my_before_ext_prep_val == 10, f"ext MySQL before prep v: {my_before_ext_prep_obs}")
                h.record_stage(
                    ext_cid,
                    "uncommitted_observe",
                    "dual",
                    {
                        "pg_in_tx_ordered": pg_ext_in_tx_ordered,
                        "in_tx_text_meta": sel_txt_meta,
                        "in_tx_binary_meta": sel_bin_meta,
                        "in_tx_binary_hex": exec_sel_bin["rows"][0][0],
                        "mysql_before_ordered": my_before_ext_ordered,
                        "mysql_before_com_query": my_before_ext_obs,
                        "mysql_before_com_stmt": my_before_ext_prep_obs,
                    },
                    capability=CAPABILITY,
                )

                ext_commit = h.pg_exec_ok(pg, "COMMIT")
                h.check(ext_commit["status"] == PGRES_COMMAND_OK and h.pg_tx_status(pg) == "I", f"ext commit: {ext_commit}")

                pg_after_ext_txt = h.pg_exec_prepared(pg, sel_stmt, ["1"], [0], 0)
                h.check(pg_after_ext_txt["rows_text"] == [["11"]], f"ext after txt: {pg_after_ext_txt}")
                pg_after_ext_bin = h.pg_exec_prepared(pg, sel_stmt, [struct.pack("!i", 1)], [1], 1)
                h.check(
                    pg_after_ext_bin["rows"] == [[struct.pack("!i", 11).hex()]],
                    f"ext after bin: {pg_after_ext_bin}",
                )
                pg_ext_after_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_ext_after_ordered["rows_text"] == [["1", "11"]], f"ext PG after ordered: {pg_ext_after_ordered}")
                my_after_ext_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_after_ext_ordered["rows"] == [["1", "11"]], f"ext MySQL after ordered: {my_after_ext_ordered}")
                my_after_ext_val, my_after_ext_obs = _read_mysql_v(h, mysql, db_d)
                h.check(my_after_ext_val == 11, f"ext MySQL after v: {my_after_ext_obs}")
                my_after_ext_prep_val, my_after_ext_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                h.check(my_after_ext_prep_val == 11, f"ext MySQL after prep v: {my_after_ext_prep_obs}")
                sentinel_ext_ordered = h.mysql_read_ordered_rows(mysql, db_e, "t")
                h.check(sentinel_ext_ordered["rows"] == [["1", "90"]], f"ext sentinel E.t: {sentinel_ext_ordered}")
                h.record_stage(
                    ext_cid,
                    "commit_and_post_commit_observe",
                    "dual",
                    {
                        "pg_after_ordered": pg_ext_after_ordered,
                        "mysql_after_ordered": my_after_ext_ordered,
                        "mysql_after_com_query": my_after_ext_obs,
                        "mysql_after_com_stmt": my_after_ext_prep_obs,
                        "sentinel_e_ordered": sentinel_ext_ordered,
                    },
                    capability=CAPABILITY,
                )

                ext_indep_committed = _verify_independent_observers(h, expected_d=11, expected_e=90)
                # Rebind prepared statement with (10, 1) to restore initial value
                h.pg_exec_ok(pg, "BEGIN")
                rebind_upd = h.pg_exec_prepared(pg, upd_stmt, ["10", "1"], [0, 0], 0)
                h.check(
                    rebind_upd["status"] == PGRES_COMMAND_OK and rebind_upd["cmd_tuples"] == "1",
                    f"ext rebind_upd: {rebind_upd}",
                )
                h.pg_exec_ok(pg, "COMMIT")
                h.check(h.pg_tx_status(pg) == "I", f"ext rebind commit tx_status: {h.pg_tx_status(pg)}")
                ext_indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.record_stage(
                    ext_cid,
                    "independent_observer_and_restore",
                    "dual",
                    {
                        "committed_snapshot": ext_indep_committed,
                        "rebind_restore_cmd": rebind_upd["command"],
                        "restored_snapshot": ext_indep_restored,
                    },
                    capability=CAPABILITY,
                )

                ext_diff = _compare_with_references(
                    h,
                    "extended_prepared",
                    pg_ref_results,
                    my_ref_results,
                    exec_upd["command"],
                    exec_upd["cmd_tuples"],
                    sel_txt_meta,
                    my_after_ext_obs["column_meta"],
                    my_after_ext_prep_obs["column_meta"],
                )

                h.record_case(
                    ext_cid,
                    {
                        "mode": mode_name,
                        "describe_select_field": desc_sel_field,
                        "in_tx_text_meta": sel_txt_meta,
                        "in_tx_binary_meta": sel_bin_meta,
                        "in_tx_binary_hex": exec_sel_bin["rows"][0][0],
                        "mysql_before_commit": my_before_ext_obs,
                        "mysql_before_commit_prepared": my_before_ext_prep_obs,
                        "mysql_after_commit": my_after_ext_obs,
                        "mysql_after_commit_prepared": my_after_ext_prep_obs,
                        "rebind_restore_cmd": rebind_upd["command"],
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
                # 3. Parameterized Extended path: PQexecParams with explicit OID_INT4 binary params
                # =============================================================
                bin_cid = f"pg_commit_extended_exec_params_binary_{mode_name}"
                h.pg_exec_ok(pg, "BEGIN")
                h.check(h.pg_tx_status(pg) == "T", f"bin BEGIN tx_status: {h.pg_tx_status(pg)}")
                bin_upd = h.pg_exec_params(
                    pg,
                    upd_sql,
                    param_types=[OID_INT4, OID_INT4],
                    param_values=[struct.pack("!i", 11), struct.pack("!i", 1)],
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
                h.check(pg_bin_in_tx_val == 11, f"bin PG in-tx v: {pg_bin_in_tx_obs}")
                pg_bin_in_tx_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_bin_in_tx_ordered["rows_text"] == [["1", "11"]], f"bin PG in-tx ordered: {pg_bin_in_tx_ordered}")
                my_bin_before_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_bin_before_ordered["rows"] == [["1", "10"]], f"bin MySQL before ordered: {my_bin_before_ordered}")
                my_bin_before_val, my_bin_before_obs = _read_mysql_v(h, mysql, db_d)
                h.check(my_bin_before_val == 10, f"bin MySQL before v: {my_bin_before_obs}")
                my_bin_before_prep_val, my_bin_before_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                h.check(my_bin_before_prep_val == 10, f"bin MySQL before prep v: {my_bin_before_prep_obs}")
                h.record_stage(
                    bin_cid,
                    "uncommitted_observe",
                    "dual",
                    {
                        "pg_in_tx_binary": pg_bin_in_tx_obs,
                        "pg_in_tx_ordered": pg_bin_in_tx_ordered,
                        "mysql_before_ordered": my_bin_before_ordered,
                        "mysql_before_com_query": my_bin_before_obs,
                        "mysql_before_com_stmt": my_bin_before_prep_obs,
                    },
                    capability=CAPABILITY,
                )

                bin_commit = h.pg_exec_ok(pg, "COMMIT")
                h.check(bin_commit["status"] == PGRES_COMMAND_OK and h.pg_tx_status(pg) == "I", f"bin commit: {bin_commit}")

                pg_bin_after_val, pg_bin_after_obs = _read_pg_v_params(h, pg, result_format=1)
                pg_txt_after_val, pg_txt_after_obs = _read_pg_v_params(h, pg, result_format=0)
                h.check(
                    pg_bin_after_val == 11 and pg_txt_after_val == 11,
                    f"bin PG after values: {pg_bin_after_obs}, {pg_txt_after_obs}",
                )
                pg_bin_after_ordered = h.pg_read_ordered_rows(pg, "public.t")
                h.check(pg_bin_after_ordered["rows_text"] == [["1", "11"]], f"bin PG after ordered: {pg_bin_after_ordered}")
                my_bin_after_ordered = h.mysql_read_ordered_rows(mysql, db_d, "t")
                h.check(my_bin_after_ordered["rows"] == [["1", "11"]], f"bin MySQL after ordered: {my_bin_after_ordered}")
                my_bin_after_val, my_bin_after_obs = _read_mysql_v(h, mysql, db_d)
                h.check(my_bin_after_val == 11, f"bin MySQL after v: {my_bin_after_obs}")
                my_bin_after_prep_val, my_bin_after_prep_obs = _read_mysql_v_prepared(h, mysql, db_d)
                h.check(my_bin_after_prep_val == 11, f"bin MySQL after prep v: {my_bin_after_prep_obs}")
                sentinel_bin_ordered = h.mysql_read_ordered_rows(mysql, db_e, "t")
                h.check(sentinel_bin_ordered["rows"] == [["1", "90"]], f"bin sentinel E.t: {sentinel_bin_ordered}")
                h.record_stage(
                    bin_cid,
                    "commit_and_post_commit_observe",
                    "dual",
                    {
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

                bin_indep_committed = _verify_independent_observers(h, expected_d=11, expected_e=90)
                # Rebind via binary PQexecParams (10, 1) to restore
                h.pg_exec_ok(pg, "BEGIN")
                bin_restore = h.pg_exec_params(
                    pg,
                    upd_sql,
                    param_types=[OID_INT4, OID_INT4],
                    param_values=[struct.pack("!i", 10), struct.pack("!i", 1)],
                    param_formats=[1, 1],
                    result_format=0,
                )
                h.check(
                    bin_restore["status"] == PGRES_COMMAND_OK and bin_restore["cmd_tuples"] == "1",
                    f"bin restore: {bin_restore}",
                )
                h.pg_exec_ok(pg, "COMMIT")
                h.check(h.pg_tx_status(pg) == "I", f"bin restore tx_status: {h.pg_tx_status(pg)}")
                bin_indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
                h.record_stage(
                    bin_cid,
                    "independent_observer_and_restore",
                    "dual",
                    {
                        "committed_snapshot": bin_indep_committed,
                        "binary_restore_cmd": bin_restore["command"],
                        "restored_snapshot": bin_indep_restored,
                    },
                    capability=CAPABILITY,
                )

                bin_diff = _compare_with_references(
                    h,
                    "extended_exec_params_binary",
                    pg_ref_results,
                    my_ref_results,
                    bin_upd["command"],
                    bin_upd["cmd_tuples"],
                    pg_bin_in_tx_obs["field_meta"],
                    my_bin_after_obs["column_meta"],
                    my_bin_after_prep_obs["column_meta"],
                )

                h.record_case(
                    bin_cid,
                    {
                        "mode": mode_name,
                        "pg_in_tx_binary": pg_bin_in_tx_obs,
                        "mysql_before_commit": my_bin_before_obs,
                        "mysql_before_commit_prepared": my_bin_before_prep_obs,
                        "pg_after_commit_binary": pg_bin_after_obs,
                        "pg_after_commit_text": pg_txt_after_obs,
                        "mysql_after_commit": my_bin_after_obs,
                        "mysql_after_commit_prepared": my_bin_after_prep_obs,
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

        # Independent fresh connections verify clean baseline before fixture cleanup
        final_clean = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "pg_commit_final_clean_state",
            final_clean,
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )


if __name__ == "__main__":
    main()
