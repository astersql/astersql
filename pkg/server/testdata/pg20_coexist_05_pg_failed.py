# Copyright 2026 AsterSQL.
"""Task 5 acceptance script: PG failed transaction state isolation from MySQL on the same server."""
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
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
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

CAPABILITY = "SESSION-TXN-FAILED.pg_failed_to_mysql"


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


def _assert_pg_error_clean(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_sqlstate: str,
    stage: str,
) -> dict[str, Any]:
    h.check(obs["status"] == PGRES_FATAL_ERROR, f"{stage}: expected PGRES_FATAL_ERROR: {obs}")
    h.check(obs["errors"].get("C") == expected_sqlstate, f"{stage}: expected SQLSTATE {expected_sqlstate}: {obs}")
    h.check(bool(obs["errors"].get("M")), f"{stage}: error message must be non-empty: {obs}")
    h.check(obs["rows"] == [], f"{stage}: pseudo-success rows present on error: {obs}")
    h.check(obs["fields"] == [], f"{stage}: pseudo-success fields present on error: {obs}")
    h.check(obs["command"] == "", f"{stage}: pseudo-success command tag on error: {obs}")
    return {
        "stage": stage,
        "sqlstate": obs["errors"].get("C", ""),
        "severity": obs["errors"].get("S", ""),
        "severity_nonlocalized": obs["errors"].get("V", ""),
        "message": obs["errors"].get("M", ""),
        "errors": dict(obs["errors"]),
    }


def _assert_mysql_stage_clean(
    h: CoexistHarness, mysql: Any, stage: str, tz_value: str
) -> dict[str, Any]:
    """Verify MySQL reads D.t == 10 (COM_QUERY + ordered + COM_STMT), sentinel E.t == 90,
    and applies session time_zone cleanly without crosstalk."""
    d_ordered = h.mysql_read_ordered_rows(mysql, h.db_d, "t")
    h.check(d_ordered["rows"] == [["1", "10"]], f"{stage}: MySQL D.t ordered mismatch: {d_ordered}")
    d_val, d_obs = _read_mysql_v(h, mysql, h.db_d, "t")
    h.check(d_val == 10, f"{stage}: MySQL D.t COM_QUERY mismatch: {d_obs}")
    d_prep_val, d_prep_obs = _read_mysql_v_prepared(h, mysql, h.db_d, "t")
    h.check(d_prep_val == 10, f"{stage}: MySQL D.t COM_STMT mismatch: {d_prep_obs}")

    e_ordered = h.mysql_read_ordered_rows(mysql, h.db_e, "t")
    h.check(e_ordered["rows"] == [["1", "90"]], f"{stage}: MySQL E.t ordered mismatch: {e_ordered}")
    e_val, e_obs = _read_mysql_v(h, mysql, h.db_e, "t")
    h.check(e_val == 90, f"{stage}: MySQL E.t mismatch: {e_obs}")

    escaped_tz = tz_value.replace("'", "''")
    set_res = h.mysql_ok(mysql, f"SET SESSION time_zone = '{escaped_tz}'")
    h.check(set_res["warnings"] == 0, f"{stage}: SET time_zone warnings: {set_res}")
    tz_res = h.mysql_ok(mysql, "SELECT @@time_zone")
    h.check(tz_res["rows"] == [[tz_value]], f"{stage}: @@time_zone mismatch (expected {tz_value}): {tz_res}")
    return {
        "stage": stage,
        "mysql_d_ordered": d_ordered,
        "mysql_d_com_query": d_obs,
        "mysql_d_com_stmt": d_prep_obs,
        "mysql_e_ordered": e_ordered,
        "set_time_zone_ok": set_res["ok"],
        "set_time_zone_status_flags": set_res["status_flags"],
        "observed_time_zone": tz_res["rows"][0][0],
    }


def _restore_mysql_tz(h: CoexistHarness, mysql: Any, orig_tz: str) -> None:
    escaped_tz = orig_tz.replace("'", "''")
    res = h.mysql_ok(mysql, f"SET SESSION time_zone = '{escaped_tz}'")
    h.check(res["warnings"] == 0, f"restore time_zone warnings: {res}")
    check = h.mysql_ok(mysql, "SELECT @@time_zone")
    h.check(check["rows"] == [[orig_tz]], f"restore time_zone mismatch: expected {orig_tz}, got {check}")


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
    """Open fresh independent PG and MySQL connections to verify zero residue."""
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
                    "w_fail_upd",
                    "UPDATE public.t SET v = $1::int4 WHERE id = $2::int4",
                    [OID_INT4, OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_fail_upd"))
            wire.send_msg(
                b"P",
                build_parse(
                    "w_fail_ins",
                    "INSERT INTO public.t (id, v) VALUES ($1::int4, $2::int4)",
                    [OID_INT4, OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_fail_ins"))
            wire.send_msg(
                b"P",
                build_parse(
                    "w_fail_sel",
                    "SELECT v FROM public.t WHERE id = $1::int4",
                    [OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_fail_sel"))
            wire.send_msg(b"C", build_close("S", "w_fail_upd"))
            wire.send_msg(b"C", build_close("S", "w_fail_ins"))
            wire.send_msg(b"C", build_close("S", "w_fail_sel"))
            wire.send_msg(b"S", b"")
            msgs = wire.read_until_ready()
            h.check(bool(msgs) and msgs[-1] == (b"Z", b"I"), f"wire describe Z: {msgs}")
            h.check(not any(tag == b"E" for tag, _ in msgs), f"wire describe error: {msgs}")

            param_descs = [parse_param_desc(body) for tag, body in msgs if tag == b"t"]
            row_descs = [parse_row_desc(body) for tag, body in msgs if tag == b"T"]
            no_data_count = sum(1 for tag, _ in msgs if tag == b"n")
            h.check(
                param_descs == [[OID_INT4, OID_INT4], [OID_INT4, OID_INT4], [OID_INT4]],
                f"param_descs: {param_descs}",
            )
            h.check(no_data_count >= 2, f"no_data_count: {no_data_count}")
            h.check(len(row_descs) == 1 and len(row_descs[0]) == 1, f"row_descs: {row_descs}")
            h.check(row_descs[0][0]["name"] == "v", f"row_desc name: {row_descs[0][0]}")
            h.check(row_descs[0][0]["oid"] == OID_INT4, f"row_desc oid: {row_descs[0][0]}")
            h.check(row_descs[0][0]["size"] == 4, f"row_desc size: {row_descs[0][0]}")

            h.record_case(
                f"pg_failed_wire_describe_{label}",
                {
                    "protocol": label,
                    "upd_param_oids": param_descs[0],
                    "ins_param_oids": param_descs[1],
                    "sel_param_oids": param_descs[2],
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
    """Replay duplicate PK (23505 -> E) -> Simple 25P02 -> Extended+Sync 25P02 -> ROLLBACK -> I
    on real PostgreSQL reference using two independent connections and a dedicated table."""
    pg_ref_a = h.open_pg_reference()
    if pg_ref_a is None:
        return None, False
    pg_ref_b = h.open_pg_reference_extra()
    h.check(pg_ref_b is not None, "PG reference observer connection failed")

    ref_table = f"pg20_ref_t5_{h.server_pid}_{h.pg_port}"
    created = False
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

        # Stage 1: BEGIN + UPDATE v = 13
        beg = h.pg_exec_ok(pg_ref_a, "BEGIN")
        h.check(beg["command"] == "BEGIN" and h.pg_tx_status(pg_ref_a) == "T", f"PG ref BEGIN: {beg}")
        upd = h.pg_exec_ok(pg_ref_a, f"UPDATE {ref_table} SET v = 13 WHERE id = 1")
        h.check(
            upd["status"] == PGRES_COMMAND_OK
            and upd["command"] == "UPDATE 1"
            and upd["cmd_tuples"] == "1",
            f"PG ref UPDATE: {upd}",
        )
        a_13, a_13_obs = _read_pg_v_simple(h, pg_ref_a, ref_table)
        a_13_bin, a_13_bin_obs = _read_pg_v_params(h, pg_ref_a, result_format=1, table=ref_table)
        b_s1, b_s1_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(
            a_13 == 13 and a_13_bin == 13 and a_13_bin_obs["raw_hex"] == "0000000d" and b_s1 == 10,
            f"PG ref stage1: a={a_13_obs}, a_bin={a_13_bin_obs}, b={b_s1_obs}",
        )

        # Stage 2: Duplicate PK -> 23505 + status E
        dup = h.pg_exec_err(
            pg_ref_a,
            f"INSERT INTO {ref_table} (id, v) VALUES (1, 99)",
            expected_sqlstate="23505",
        )
        dup_err = _assert_pg_error_clean(h, dup, "23505", "pg_ref_stage2_dup_pk")
        h.check(h.pg_tx_status(pg_ref_a) == "E", f"PG ref status after 23505: {h.pg_tx_status(pg_ref_a)}")
        b_s2, b_s2_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(b_s2 == 10, f"PG ref observer after 23505: {b_s2_obs}")

        # Stage 3: Simple SELECT in failed tx -> 25P02 + status stays E
        simple_fail = h.pg_exec_err(
            pg_ref_a,
            f"SELECT v FROM {ref_table} WHERE id = 1",
            expected_sqlstate="25P02",
        )
        simple_err = _assert_pg_error_clean(h, simple_fail, "25P02", "pg_ref_stage3_simple_select")
        h.check(h.pg_tx_status(pg_ref_a) == "E", f"PG ref status after simple 25P02: {h.pg_tx_status(pg_ref_a)}")
        b_s3, b_s3_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(b_s3 == 10, f"PG ref observer after simple 25P02: {b_s3_obs}")

        # Stage 4: Extended PQexecParams (text + binary, ending in wire Sync) -> 25P02 + status stays E
        ext_txt_fail = h.pg_exec_params(
            pg_ref_a,
            f"SELECT v FROM {ref_table} WHERE id = $1::int4",
            param_types=[OID_INT4],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        ext_txt_err = _assert_pg_error_clean(h, ext_txt_fail, "25P02", "pg_ref_stage4_ext_text")
        h.check(h.pg_tx_status(pg_ref_a) == "E", f"PG ref status after ext text 25P02: {h.pg_tx_status(pg_ref_a)}")

        ext_bin_fail = h.pg_exec_params(
            pg_ref_a,
            f"SELECT v FROM {ref_table} WHERE id = $1::int4",
            param_types=[OID_INT4],
            param_values=[struct.pack("!i", 1)],
            param_formats=[1],
            result_format=1,
        )
        ext_bin_err = _assert_pg_error_clean(h, ext_bin_fail, "25P02", "pg_ref_stage4_ext_binary")
        h.check(h.pg_tx_status(pg_ref_a) == "E", f"PG ref status after ext bin 25P02: {h.pg_tx_status(pg_ref_a)}")
        b_s4, b_s4_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(b_s4 == 10, f"PG ref observer after ext 25P02: {b_s4_obs}")

        # Stage 5: ROLLBACK -> I; both connections read 10
        rb = h.pg_exec_ok(pg_ref_a, "ROLLBACK")
        h.check(
            rb["status"] == PGRES_COMMAND_OK
            and rb["command"] == "ROLLBACK"
            and h.pg_tx_status(pg_ref_a) == "I",
            f"PG ref ROLLBACK: {rb}",
        )
        a_rec, a_rec_obs = _read_pg_v_simple(h, pg_ref_a, ref_table)
        a_rec_bin, a_rec_bin_obs = _read_pg_v_params(h, pg_ref_a, result_format=1, table=ref_table)
        b_rec, b_rec_obs = _read_pg_v_simple(h, pg_ref_b, ref_table)
        h.check(
            a_rec == 10
            and a_rec_bin == 10
            and a_rec_bin_obs["raw_hex"] == "0000000a"
            and b_rec == 10
            and h.pg_tx_status(pg_ref_a) == "I",
            f"PG ref recovery: a={a_rec_obs}, a_bin={a_rec_bin_obs}, b={b_rec_obs}",
        )

        exact_pg = h.mark_pg_reference_replayed("pg_failed_pg_reference_replay")
        results = {
            "table": ref_table,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": exact_pg,
            "update_command": upd["command"],
            "update_tuples": upd["cmd_tuples"],
            "rollback_command": rb["command"],
            "writer_in_tx_13": a_13_obs,
            "writer_in_tx_13_binary": a_13_bin_obs,
            "first_error_23505": dup_err,
            "simple_25P02": simple_err,
            "extended_text_25P02": ext_txt_err,
            "extended_binary_25P02": ext_bin_err,
            "observer_stages": [b_s1_obs, b_s2_obs, b_s3_obs, b_s4_obs],
            "writer_recovered": a_rec_obs,
            "writer_recovered_binary": a_rec_bin_obs,
            "observer_recovered": b_rec_obs,
        }
        h.record_stage(
            "pg_failed_reference",
            "pg_dual_conn_replay",
            "pg",
            results,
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
    """Replay MySQL COM_QUERY, COM_STMT_PREPARE/EXECUTE reads and session time_zone rotation
    on real MySQL 8 reference using two independent sessions and a dedicated database."""
    my_ref_a = h.open_mysql_reference()
    if my_ref_a is None:
        return None
    my_ref_b = h.open_mysql_reference_extra()
    h.check(my_ref_b is not None, "MySQL reference second session failed")

    ref_db = f"pg20_ref_t5_{h.server_pid}_{h.mysql_port}"
    created = False
    orig_tz_a = ""
    try:
        for conn in (my_ref_a, my_ref_b):
            h.mysql_ok(conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            h.mysql_ok(conn, "SET autocommit = 1")
            iso = h.mysql_ok(conn, "SELECT @@transaction_isolation, @@autocommit")
            h.check(iso["rows"] == [["READ-COMMITTED", "1"]], f"MySQL ref iso: {iso}")

        orig_tz_a = h.mysql_ok(my_ref_a, "SELECT @@time_zone")["rows"][0][0]
        orig_tz_b = h.mysql_ok(my_ref_b, "SELECT @@time_zone")["rows"][0][0]

        h.mysql_ok(my_ref_a, f"CREATE DATABASE `{ref_db}`")
        created = True
        h.mysql_ok(my_ref_a, f"CREATE TABLE `{ref_db}`.t (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref_a, f"INSERT INTO `{ref_db}`.t VALUES (1, 10)")

        tz_rotations: list[dict[str, Any]] = []
        for stage, tz_val in (
            ("after_write_13", "+00:00"),
            ("after_23505", "+01:00"),
            ("after_25P02_simple", "+02:00"),
            ("after_25P02_extended_sync", "+00:00"),
        ):
            v_q, obs_q = _read_mysql_v(h, my_ref_a, ref_db, "t")
            v_s, obs_s = _read_mysql_v_prepared(h, my_ref_a, ref_db, "t")
            h.check(v_q == 10 and v_s == 10, f"MySQL ref {stage} read: {obs_q}, {obs_s}")
            set_res = h.mysql_ok(my_ref_a, f"SET SESSION time_zone = '{tz_val}'")
            h.check(set_res["warnings"] == 0, f"MySQL ref SET time_zone warnings: {set_res}")
            tz_a = h.mysql_ok(my_ref_a, "SELECT @@time_zone")["rows"][0][0]
            tz_b = h.mysql_ok(my_ref_b, "SELECT @@time_zone")["rows"][0][0]
            h.check(tz_a == tz_val, f"MySQL ref {stage} tz_a mismatch: {tz_a} vs {tz_val}")
            h.check(tz_b == orig_tz_b, f"MySQL ref {stage} session B tz crosstalk: {tz_b} vs {orig_tz_b}")
            tz_rotations.append(
                {
                    "stage": stage,
                    "com_query": obs_q,
                    "com_stmt": obs_s,
                    "observed_tz_a": tz_a,
                    "observed_tz_b": tz_b,
                }
            )

        _restore_mysql_tz(h, my_ref_a, orig_tz_a)
        final_q_val, final_q_obs = _read_mysql_v(h, my_ref_a, ref_db, "t")
        final_s_val, final_s_obs = _read_mysql_v_prepared(h, my_ref_a, ref_db, "t")
        h.check(final_q_val == 10 and final_s_val == 10, f"MySQL ref final: {final_q_obs}, {final_s_obs}")

        h.mark_mysql_reference_replayed("pg_failed_mysql_reference_replay")
        results = {
            "database": ref_db,
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "orig_tz_a": orig_tz_a,
            "orig_tz_b": orig_tz_b,
            "rotations": tz_rotations,
            "final_com_query": final_q_obs,
            "final_com_stmt": final_s_obs,
        }
        h.record_stage(
            "pg_failed_reference",
            "mysql_dual_conn_replay",
            "mysql",
            results,
            capability=CAPABILITY,
        )
        return results
    finally:
        if orig_tz_a:
            try:
                _restore_mysql_tz(h, my_ref_a, orig_tz_a)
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
    label: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    *,
    local_update_cmd: str,
    local_rollback_cmd: str,
    local_first_sqlstate: str,
    local_simple_25p02: str,
    local_ext_25p02: str,
    local_pg_field: dict[str, Any],
    local_my_com_query_col: dict[str, Any],
    local_my_com_stmt_col: dict[str, Any],
) -> dict[str, Any]:
    diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
    if pg_ref is not None:
        h.check(
            local_update_cmd == pg_ref["update_command"],
            f"PG ref update_command mismatch ({label}): local={local_update_cmd} ref={pg_ref['update_command']}",
        )
        h.check(
            local_rollback_cmd == pg_ref["rollback_command"],
            f"PG ref rollback_command mismatch ({label}): local={local_rollback_cmd} ref={pg_ref['rollback_command']}",
        )
        h.check(
            local_first_sqlstate == pg_ref["first_error_23505"]["sqlstate"],
            f"PG ref 23505 SQLSTATE mismatch ({label}): local={local_first_sqlstate} ref={pg_ref['first_error_23505']}",
        )
        h.check(
            local_simple_25p02 == pg_ref["simple_25P02"]["sqlstate"],
            f"PG ref simple 25P02 mismatch ({label}): local={local_simple_25p02} ref={pg_ref['simple_25P02']}",
        )
        h.check(
            local_ext_25p02 == pg_ref["extended_text_25P02"]["sqlstate"],
            f"PG ref extended 25P02 mismatch ({label}): local={local_ext_25p02} ref={pg_ref['extended_text_25P02']}",
        )
        ref_field = pg_ref["writer_recovered"]["field_meta"]
        h.check(local_pg_field["name"] == ref_field["name"], f"PG field name diff ({label}): {local_pg_field} vs {ref_field}")
        h.check(local_pg_field["oid"] == ref_field["oid"], f"PG field oid diff ({label}): {local_pg_field} vs {ref_field}")
        h.check(local_pg_field["size"] == ref_field["size"], f"PG field size diff ({label}): {local_pg_field} vs {ref_field}")
        h.check(local_pg_field["format"] == ref_field["format"], f"PG field fmt diff ({label}): {local_pg_field} vs {ref_field}")
        diff["pg"] = {
            "compared": True,
            "server_version_num": pg_ref["server_version_num"],
            "exact_target_180006": pg_ref["exact_target_180006"],
            "core_match": True,
            "sqlstates_match": {
                "first_error": local_first_sqlstate,
                "simple_aborted": local_simple_25p02,
                "extended_aborted": local_ext_25p02,
            },
            "metadata_deltas": {
                k: {"local": local_pg_field[k], "ref": ref_field[k]}
                for k in ("mod", "table", "attribute")
                if local_pg_field[k] != ref_field[k]
            },
        }
    if my_ref is not None:
        ref_q_col = my_ref["final_com_query"]["column_meta"]
        ref_s_col = my_ref["final_com_stmt"]["column_meta"]
        for proto_lbl, loc, ref in (
            ("com_query", local_my_com_query_col, ref_q_col),
            ("com_stmt", local_my_com_stmt_col, ref_s_col),
        ):
            h.check(loc["name"] == ref["name"], f"MySQL {proto_lbl} name diff ({label}): {loc} vs {ref}")
            h.check(loc["type_code"] == ref["type_code"], f"MySQL {proto_lbl} type_code diff ({label}): {loc} vs {ref}")
            h.check(loc["charset"] == ref["charset"], f"MySQL {proto_lbl} charset diff ({label}): {loc} vs {ref}")
            h.check(loc["decimals"] == ref["decimals"], f"MySQL {proto_lbl} decimals diff ({label}): {loc} vs {ref}")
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


def _run_libpq_failed_path(
    h: CoexistHarness,
    mode_name: str,
    extra_params: dict[str, str],
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    cid = f"pg_failed_libpq_{mode_name}"
    pg = h.open_pg(dbname=h.db_d, extra_params=extra_params)
    mysql = h.open_mysql()
    orig_tz = ""
    try:
        h.configure_rc_isolation(pg, mysql)
        h.reset_business_rows(mysql, d_val=10, e_val=90)
        identity = _verify_mapping_and_identity(h, pg, mysql, mode_name)
        orig_pg_tz = identity["pg_session"]["timezone"]
        orig_tz = identity["mysql_session"]["time_zone"]
        h.record_stage(cid, "init_and_mapping", "dual", identity, capability=CAPABILITY)

        # Stage 1: PG BEGIN + UPDATE v = 13
        beg_obs = h.pg_exec_ok(pg, "BEGIN")
        h.check(beg_obs["command"] == "BEGIN", f"libpq BEGIN cmd: {beg_obs}")
        h.check(h.pg_tx_status(pg) == "T", f"libpq BEGIN tx_status: {h.pg_tx_status(pg)}")
        upd_obs = h.pg_exec_ok(pg, "UPDATE public.t SET v = 13 WHERE id = 1")
        h.check(
            upd_obs["status"] == PGRES_COMMAND_OK
            and upd_obs["command"] == "UPDATE 1"
            and upd_obs["cmd_tuples"] == "1",
            f"libpq UPDATE 13: {upd_obs}",
        )
        pg_13_ordered = h.pg_read_ordered_rows(pg, "public.t")
        h.check(pg_13_ordered["rows_text"] == [["1", "13"]], f"libpq PG ordered 13: {pg_13_ordered}")
        pg_13_val, pg_13_obs = _read_pg_v_simple(h, pg)
        pg_13_bin_val, pg_13_bin_obs = _read_pg_v_params(h, pg, result_format=1)
        h.check(
            pg_13_val == 13 and pg_13_bin_val == 13 and pg_13_bin_obs["raw_hex"] == "0000000d",
            f"libpq PG in-tx 13: {pg_13_obs}, {pg_13_bin_obs}",
        )
        my_stage1 = _assert_mysql_stage_clean(h, mysql, "after_write_13", "+00:00")
        pg_tz_s1 = h.pg_exec_ok(pg, "SHOW TimeZone")["rows_text"][0][0]
        h.check(pg_tz_s1 == orig_pg_tz, f"PG timezone crosstalk after stage1: {pg_tz_s1} vs {orig_pg_tz}")
        h.record_stage(
            cid,
            "stage1_begin_write_13",
            "dual",
            {
                "update_command": upd_obs["command"],
                "update_tuples": upd_obs["cmd_tuples"],
                "pg_tx_status": h.pg_tx_status(pg),
                "pg_ordered": pg_13_ordered,
                "pg_simple": pg_13_obs,
                "pg_binary": pg_13_bin_obs,
                "pg_timezone": pg_tz_s1,
                "mysql_stage": my_stage1,
            },
            capability=CAPABILITY,
        )

        # Stage 2: Duplicate PK -> SQLSTATE 23505, tx status becomes E; record first_error
        dup_obs = h.pg_exec_err(
            pg,
            "INSERT INTO public.t (id, v) VALUES (1, 99)",
            expected_sqlstate="23505",
        )
        first_error = _assert_pg_error_clean(h, dup_obs, "23505", "stage2_dup_pk_23505")
        first_error["sql"] = "INSERT INTO public.t (id, v) VALUES (1, 99)"
        first_error["tx_status"] = h.pg_tx_status(pg)
        h.check(first_error["tx_status"] == "E", f"libpq tx_status after 23505: {first_error}")
        my_stage2 = _assert_mysql_stage_clean(h, mysql, "after_23505", "+01:00")
        h.record_stage(
            cid,
            "stage2_dup_pk_23505",
            "dual",
            {
                "first_error": first_error,
                "pg_tx_status": h.pg_tx_status(pg),
                "mysql_stage": my_stage2,
            },
            capability=CAPABILITY,
        )

        # Stage 3: Subsequent Simple SELECT in failed tx -> SQLSTATE 25P02, tx status stays E
        sel_fail_obs = h.pg_exec_err(
            pg,
            "SELECT v FROM public.t WHERE id = 1",
            expected_sqlstate="25P02",
        )
        simple_25p02 = _assert_pg_error_clean(h, sel_fail_obs, "25P02", "stage3_simple_select_25P02")
        simple_25p02["tx_status"] = h.pg_tx_status(pg)
        h.check(simple_25p02["tx_status"] == "E", f"libpq tx_status after simple 25P02: {simple_25p02}")
        h.check(
            first_error["sqlstate"] == "23505" and first_error["stage"] == "stage2_dup_pk_23505",
            f"first_error overwritten after stage3: {first_error}",
        )
        my_stage3 = _assert_mysql_stage_clean(h, mysql, "after_25P02_simple", "+02:00")
        h.record_stage(
            cid,
            "stage3_simple_select_25P02",
            "dual",
            {
                "first_error_preserved": first_error["sqlstate"],
                "simple_25P02": simple_25p02,
                "pg_tx_status": h.pg_tx_status(pg),
                "mysql_stage": my_stage3,
            },
            capability=CAPABILITY,
        )

        # Stage 4: Extended PQexecParams (text + binary, ending with wire Sync) -> 25P02, stays E
        ext_txt_fail = h.pg_exec_params(
            pg,
            "SELECT v FROM public.t WHERE id = $1::int4",
            param_types=[OID_INT4],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        ext_txt_err = _assert_pg_error_clean(h, ext_txt_fail, "25P02", "stage4_extended_text_25P02")
        ext_txt_err["tx_status"] = h.pg_tx_status(pg)
        h.check(ext_txt_err["tx_status"] == "E", f"libpq tx_status after ext text 25P02: {ext_txt_err}")

        ext_bin_fail = h.pg_exec_params(
            pg,
            "SELECT v FROM public.t WHERE id = $1::int4",
            param_types=[OID_INT4],
            param_values=[struct.pack("!i", 1)],
            param_formats=[1],
            result_format=1,
        )
        ext_bin_err = _assert_pg_error_clean(h, ext_bin_fail, "25P02", "stage4_extended_binary_25P02")
        ext_bin_err["tx_status"] = h.pg_tx_status(pg)
        h.check(ext_bin_err["tx_status"] == "E", f"libpq tx_status after ext bin 25P02: {ext_bin_err}")
        h.check(
            first_error["sqlstate"] == "23505" and first_error["stage"] == "stage2_dup_pk_23505",
            f"first_error overwritten after stage4: {first_error}",
        )
        my_stage4 = _assert_mysql_stage_clean(h, mysql, "after_25P02_extended_sync", "+00:00")
        h.record_stage(
            cid,
            "stage4_extended_sync_25P02",
            "dual",
            {
                "first_error_preserved": first_error["sqlstate"],
                "extended_text_25P02": ext_txt_err,
                "extended_binary_25P02": ext_bin_err,
                "pg_tx_status": h.pg_tx_status(pg),
                "mysql_stage": my_stage4,
            },
            capability=CAPABILITY,
        )

        # Stage 5: ROLLBACK restores status I; original A and M both read 10 and no tz crosstalk
        rb_obs = h.pg_exec_ok(pg, "ROLLBACK")
        h.check(
            rb_obs["status"] == PGRES_COMMAND_OK and rb_obs["command"] == "ROLLBACK",
            f"libpq ROLLBACK: {rb_obs}",
        )
        h.check(h.pg_tx_status(pg) == "I", f"libpq tx_status after ROLLBACK: {h.pg_tx_status(pg)}")

        pg_rec_ordered = h.pg_read_ordered_rows(pg, "public.t")
        h.check(pg_rec_ordered["rows_text"] == [["1", "10"]], f"libpq PG recovered ordered: {pg_rec_ordered}")
        pg_rec_val, pg_rec_obs = _read_pg_v_simple(h, pg)
        pg_rec_bin_val, pg_rec_bin_obs = _read_pg_v_params(h, pg, result_format=1)
        h.check(
            pg_rec_val == 10
            and pg_rec_bin_val == 10
            and pg_rec_bin_obs["raw_hex"] == "0000000a"
            and h.pg_tx_status(pg) == "I",
            f"libpq PG recovered reads: {pg_rec_obs}, {pg_rec_bin_obs}",
        )
        pg_tz_after = h.pg_exec_ok(pg, "SHOW TimeZone")["rows_text"][0][0]
        h.check(
            pg_tz_after == orig_pg_tz,
            f"PG timezone polluted by MySQL rotations: {pg_tz_after} vs {orig_pg_tz}",
        )

        my_rec_ordered = h.mysql_read_ordered_rows(mysql, h.db_d, "t")
        my_rec_val, my_rec_obs = _read_mysql_v(h, mysql, h.db_d, "t")
        my_rec_prep_val, my_rec_prep_obs = _read_mysql_v_prepared(h, mysql, h.db_d, "t")
        sentinel_ordered = h.mysql_read_ordered_rows(mysql, h.db_e, "t")
        h.check(
            my_rec_ordered["rows"] == [["1", "10"]]
            and my_rec_val == 10
            and my_rec_prep_val == 10
            and sentinel_ordered["rows"] == [["1", "90"]],
            f"libpq MySQL recovered reads: {my_rec_ordered}, {my_rec_obs}, {my_rec_prep_obs}, {sentinel_ordered}",
        )
        _restore_mysql_tz(h, mysql, orig_tz)
        h.record_stage(
            cid,
            "stage5_rollback_and_recover",
            "dual",
            {
                "rollback_command": rb_obs["command"],
                "pg_tx_status": h.pg_tx_status(pg),
                "pg_timezone_unchanged": pg_tz_after,
                "pg_recovered_ordered": pg_rec_ordered,
                "pg_recovered_simple": pg_rec_obs,
                "pg_recovered_binary": pg_rec_bin_obs,
                "mysql_recovered_ordered": my_rec_ordered,
                "mysql_recovered_com_query": my_rec_obs,
                "mysql_recovered_com_stmt": my_rec_prep_obs,
                "sentinel_e_ordered": sentinel_ordered,
                "mysql_restored_time_zone": orig_tz,
            },
            capability=CAPABILITY,
        )

        # Stage 6: Independent fresh observer check BEFORE restore, then restore and re-check
        indep_rolled_back = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.reset_business_rows(mysql, d_val=10, e_val=90)
        indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.record_stage(
            cid,
            "stage6_independent_observer_and_restore",
            "dual",
            {"rolled_back_snapshot": indep_rolled_back, "restored_snapshot": indep_restored},
            capability=CAPABILITY,
        )

        ref_diff = _compare_with_references(
            h,
            cid,
            pg_ref,
            my_ref,
            local_update_cmd=upd_obs["command"],
            local_rollback_cmd=rb_obs["command"],
            local_first_sqlstate=first_error["sqlstate"],
            local_simple_25p02=simple_25p02["sqlstate"],
            local_ext_25p02=ext_txt_err["sqlstate"],
            local_pg_field=pg_rec_obs["field_meta"],
            local_my_com_query_col=my_rec_obs["column_meta"],
            local_my_com_stmt_col=my_rec_prep_obs["column_meta"],
        )

        h.record_case(
            cid,
            {
                "mode": mode_name,
                "server_pid": h.server_pid,
                "pg_backend_pid": h.pq.backend_pid(pg),
                "pg_protocol_version": h.pq.protocol_version(pg),
                "mysql_connection_id": mysql.connection_id,
                "first_error": first_error,
                "simple_25P02": simple_25p02,
                "extended_text_25P02": ext_txt_err,
                "extended_binary_25P02": ext_bin_err,
                "mysql_stages": [my_stage1, my_stage2, my_stage3, my_stage4],
                "pg_recovered": pg_rec_obs,
                "pg_recovered_binary": pg_rec_bin_obs,
                "mysql_recovered": my_rec_obs,
                "mysql_recovered_prepared": my_rec_prep_obs,
                "sentinel_e": sentinel_ordered,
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
        if orig_tz:
            try:
                _restore_mysql_tz(h, mysql, orig_tz)
            except Exception:
                pass
        if h.pg_tx_status(pg) in ("T", "E"):
            h.pg_exec(pg, "ROLLBACK")
        h.close_pg(pg)
        h.close_mysql(mysql)


def _wire_ready_status(h: CoexistHarness, msgs: list[tuple[bytes, bytes]]) -> str:
    h.check(bool(msgs) and msgs[-1][0] == b"Z", f"expected ReadyForQuery Z: {msgs}")
    return msgs[-1][1].decode("ascii", errors="replace")


def _wire_error_fields(msgs: list[tuple[bytes, bytes]]) -> list[dict[str, str]]:
    return [parse_error_fields(body) for tag, body in msgs if tag == b"E"]


def _wire_command_tags(msgs: list[tuple[bytes, bytes]]) -> list[str]:
    return [body.rstrip(b"\x00").decode("ascii", errors="replace") for tag, body in msgs if tag == b"C"]


def _wire_msg_tags(msgs: list[tuple[bytes, bytes]]) -> list[str]:
    return [tag.decode("ascii", errors="replace") for tag, _ in msgs]


def _run_raw_extended_sync_path(
    h: CoexistHarness,
    proto_ver: int,
    label: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    cid = f"pg_failed_raw_extended_sync_{label}"
    wire = h.open_pg_wire(dbname=h.db_d, version=proto_ver)
    mysql = h.open_mysql()
    orig_tz = ""
    try:
        h.mysql_ok(mysql, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.mysql_ok(mysql, "SET autocommit = 1")
        h.reset_business_rows(mysql, d_val=10, e_val=90)
        my_ctx = h.capture_mysql_session_context(mysql)
        orig_tz = my_ctx["time_zone"]
        h.check(my_ctx["transaction_isolation"] == "READ-COMMITTED", f"wire MySQL iso: {my_ctx}")
        h.check(my_ctx["autocommit"] == "1", f"wire MySQL autocommit: {my_ctx}")

        wire.send_msg(b"Q", b"SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED\x00")
        iso_set_msgs = wire.read_until_ready()
        h.check(not _wire_error_fields(iso_set_msgs), f"wire set RC err: {iso_set_msgs}")
        h.check(_wire_ready_status(h, iso_set_msgs) == "I", f"wire set RC ready: {iso_set_msgs}")

        wire.send_msg(b"Q", b"SHOW transaction_isolation\x00")
        iso_msgs = wire.read_until_ready()
        iso_rows = [parse_data_row(body) for tag, body in iso_msgs if tag == b"D"]
        h.check(iso_rows == [[b"read committed"]], f"wire SHOW isolation: {iso_rows}")

        wire.send_msg(b"Q", b"SELECT current_database(), current_schema()\x00")
        ctx_msgs = wire.read_until_ready()
        ctx_rows = [parse_data_row(body) for tag, body in ctx_msgs if tag == b"D"]
        h.check(ctx_rows == [[h.db_d.encode("utf-8"), b"public"]], f"wire ctx: {ctx_rows}")

        wire.send_msg(b"Q", b"SHOW TimeZone\x00")
        tz_msgs = wire.read_until_ready()
        tz_rows = [parse_data_row(body) for tag, body in tz_msgs if tag == b"D"]
        h.check(len(tz_rows) == 1 and tz_rows[0][0] is not None, f"wire SHOW TimeZone: {tz_rows}")
        orig_pg_tz = tz_rows[0][0].decode("utf-8", errors="replace")

        wire.send_msg(b"Q", b"SELECT id, v FROM public.t ORDER BY id\x00")
        init_msgs = wire.read_until_ready()
        init_rows = [parse_data_row(body) for tag, body in init_msgs if tag == b"D"]
        h.check(init_rows == [[b"1", b"10"]], f"wire init ordered: {init_rows}")
        my_d_init = h.mysql_read_ordered_rows(mysql, h.db_d, "t")
        my_e_init = h.mysql_read_ordered_rows(mysql, h.db_e, "t")
        h.check(my_d_init["rows"] == [["1", "10"]], f"wire MySQL D.t init: {my_d_init}")
        h.check(my_e_init["rows"] == [["1", "90"]], f"wire MySQL E.t init: {my_e_init}")
        h.record_stage(
            cid,
            "init_and_mapping",
            "dual",
            {
                "protocol": label,
                "pg_current_database": h.db_d,
                "pg_current_schema": "public",
                "pg_timezone": orig_pg_tz,
                "pg_isolation": "read committed",
                "mysql_session": my_ctx,
                "mysql_d_init": my_d_init,
                "mysql_e_init": my_e_init,
            },
            capability=CAPABILITY,
        )

        # Stage 1: BEGIN + Extended Parse/Describe/Bind/Execute/Sync UPDATE v = 13
        wire.send_msg(b"Q", b"BEGIN\x00")
        beg_msgs = wire.read_until_ready()
        h.check(not _wire_error_fields(beg_msgs), f"wire BEGIN err: {beg_msgs}")
        h.check(_wire_command_tags(beg_msgs) == ["BEGIN"], f"wire BEGIN tags: {beg_msgs}")
        h.check(_wire_ready_status(h, beg_msgs) == "T", f"wire BEGIN ready: {beg_msgs}")

        wire.send_msg(
            b"P",
            build_parse(
                "w_upd13",
                "UPDATE public.t SET v = $1::int4 WHERE id = $2::int4",
                [OID_INT4, OID_INT4],
            ),
        )
        wire.send_msg(b"D", build_describe("S", "w_upd13"))
        wire.send_msg(b"B", build_bind("", "w_upd13", [0, 0], ["13", "1"], [0]))
        wire.send_msg(b"E", build_execute("", 0))
        wire.send_msg(b"S", b"")
        upd_msgs = wire.read_until_ready()
        h.check(not _wire_error_fields(upd_msgs), f"wire upd13 err: {upd_msgs}")
        h.check(_wire_command_tags(upd_msgs) == ["UPDATE 1"], f"wire upd13 cmd tags: {upd_msgs}")
        upd_pdescs = [parse_param_desc(body) for tag, body in upd_msgs if tag == b"t"]
        h.check(upd_pdescs == [[OID_INT4, OID_INT4]], f"wire upd13 param_desc: {upd_pdescs}")
        h.check(any(tag == b"n" for tag, _ in upd_msgs), f"wire upd13 NoData: {upd_msgs}")
        h.check(_wire_ready_status(h, upd_msgs) == "T", f"wire upd13 ready: {upd_msgs}")

        wire.send_msg(b"Q", b"SELECT id, v FROM public.t ORDER BY id\x00")
        sel13_msgs = wire.read_until_ready()
        h.check(_wire_ready_status(h, sel13_msgs) == "T", f"wire sel13 ready: {sel13_msgs}")
        rows13 = [parse_data_row(body) for tag, body in sel13_msgs if tag == b"D"]
        h.check(rows13 == [[b"1", b"13"]], f"wire sel13 rows: {rows13}")
        my_stage1 = _assert_mysql_stage_clean(h, mysql, "wire_after_write_13", "+00:00")
        h.record_stage(
            cid,
            "stage1_begin_write_13",
            "dual",
            {
                "protocol": label,
                "upd_msg_tags": _wire_msg_tags(upd_msgs),
                "upd_cmd_tags": _wire_command_tags(upd_msgs),
                "upd_param_desc": upd_pdescs[0],
                "pg_in_tx_ordered": [["1", "13"]],
                "pg_ready": _wire_ready_status(h, sel13_msgs),
                "mysql_stage": my_stage1,
            },
            capability=CAPABILITY,
        )

        # Stage 2: Extended duplicate PK insert -> 23505 + ReadyForQuery 'E', no pseudo-success frame
        wire.send_msg(
            b"P",
            build_parse(
                "w_dup",
                "INSERT INTO public.t (id, v) VALUES ($1::int4, $2::int4)",
                [OID_INT4, OID_INT4],
            ),
        )
        wire.send_msg(b"B", build_bind("", "w_dup", [0, 0], ["1", "99"], [0]))
        wire.send_msg(b"E", build_execute("", 0))
        wire.send_msg(b"S", b"")
        dup_msgs = wire.read_until_ready()
        dup_errs = _wire_error_fields(dup_msgs)
        h.check(bool(dup_errs) and dup_errs[0].get("C") == "23505", f"wire dup 23505: {dup_msgs}")
        h.check(bool(dup_errs[0].get("M")), f"wire dup error msg empty: {dup_errs}")
        h.check(not any(tag == b"C" for tag, _ in dup_msgs), f"wire dup pseudo CommandComplete: {dup_msgs}")
        h.check(not any(tag == b"D" for tag, _ in dup_msgs), f"wire dup pseudo DataRow: {dup_msgs}")
        h.check(_wire_ready_status(h, dup_msgs) == "E", f"wire dup ready != E: {dup_msgs}")
        first_error = {
            "stage": "stage2_dup_pk_23505",
            "sql": "INSERT INTO public.t (id, v) VALUES ($1::int4, $2::int4)",
            "sqlstate": dup_errs[0].get("C", ""),
            "ready": _wire_ready_status(h, dup_msgs),
            "msg_tags": _wire_msg_tags(dup_msgs),
            "errors": dict(dup_errs[0]),
        }
        my_stage2 = _assert_mysql_stage_clean(h, mysql, "wire_after_23505", "+01:00")
        h.record_stage(
            cid,
            "stage2_dup_pk_23505",
            "dual",
            {"first_error": first_error, "mysql_stage": my_stage2},
            capability=CAPABILITY,
        )

        # Stage 3: Simple SELECT + Extended SELECT in failed tx -> both 25P02, no DataRow/CommandComplete, ready 'E'
        wire.send_msg(b"Q", b"SELECT v FROM public.t WHERE id = 1\x00")
        simple_fail_msgs = wire.read_until_ready()
        simple_fail_errs = _wire_error_fields(simple_fail_msgs)
        h.check(
            bool(simple_fail_errs) and simple_fail_errs[0].get("C") == "25P02",
            f"wire simple 25P02: {simple_fail_msgs}",
        )
        h.check(not any(tag in (b"D", b"C") for tag, _ in simple_fail_msgs), f"wire simple pseudo frame: {simple_fail_msgs}")
        h.check(_wire_ready_status(h, simple_fail_msgs) == "E", f"wire simple ready != E: {simple_fail_msgs}")

        wire.send_msg(
            b"P",
            build_parse(
                "w_sel_fail",
                "SELECT v FROM public.t WHERE id = $1::int4",
                [OID_INT4],
            ),
        )
        wire.send_msg(b"B", build_bind("", "w_sel_fail", [0], ["1"], [0]))
        wire.send_msg(b"E", build_execute("", 0))
        wire.send_msg(b"S", b"")
        sel_fail_msgs = wire.read_until_ready()
        sel_fail_errs = _wire_error_fields(sel_fail_msgs)
        h.check(
            bool(sel_fail_errs) and sel_fail_errs[0].get("C") == "25P02",
            f"wire ext 25P02: {sel_fail_msgs}",
        )
        h.check(not any(tag in (b"D", b"C") for tag, _ in sel_fail_msgs), f"wire ext pseudo frame: {sel_fail_msgs}")
        h.check(_wire_ready_status(h, sel_fail_msgs) == "E", f"wire ext ready != E: {sel_fail_msgs}")
        h.check(
            first_error["sqlstate"] == "23505" and first_error["stage"] == "stage2_dup_pk_23505",
            f"wire first_error overwritten: {first_error}",
        )
        my_stage3 = _assert_mysql_stage_clean(h, mysql, "wire_after_25P02", "+02:00")
        h.record_stage(
            cid,
            "stage3_simple_and_extended_25P02",
            "dual",
            {
                "first_error_preserved": first_error["sqlstate"],
                "simple_25P02_error": simple_fail_errs[0],
                "simple_msg_tags": _wire_msg_tags(simple_fail_msgs),
                "simple_ready": _wire_ready_status(h, simple_fail_msgs),
                "extended_25P02_error": sel_fail_errs[0],
                "extended_msg_tags": _wire_msg_tags(sel_fail_msgs),
                "extended_ready": _wire_ready_status(h, sel_fail_msgs),
                "mysql_stage": my_stage3,
            },
            capability=CAPABILITY,
        )

        # Stage 4: Explicit standalone Sync while in failed state -> MUST keep ReadyForQuery 'E'
        wire.send_msg(b"S", b"")
        sync_msgs_1 = wire.read_until_ready()
        h.check(
            sync_msgs_1 == [(b"Z", b"E")],
            f"standalone Sync #1 cleared or altered failed status E: {sync_msgs_1}",
        )
        wire.send_msg(b"S", b"")
        sync_msgs_2 = wire.read_until_ready()
        h.check(
            sync_msgs_2 == [(b"Z", b"E")],
            f"standalone Sync #2 cleared or altered failed status E: {sync_msgs_2}",
        )
        h.check(first_error["sqlstate"] == "23505", f"first_error lost after Sync: {first_error}")
        my_stage4 = _assert_mysql_stage_clean(h, mysql, "wire_after_standalone_sync", "+00:00")
        h.record_stage(
            cid,
            "stage4_standalone_sync_stays_E",
            "dual",
            {
                "first_error_preserved": first_error["sqlstate"],
                "sync1_tags": _wire_msg_tags(sync_msgs_1),
                "sync1_ready": _wire_ready_status(h, sync_msgs_1),
                "sync2_tags": _wire_msg_tags(sync_msgs_2),
                "sync2_ready": _wire_ready_status(h, sync_msgs_2),
                "mysql_stage": my_stage4,
            },
            capability=CAPABILITY,
        )

        # Stage 5: ROLLBACK -> ReadyForQuery 'I' and subsequent valid query returns 10
        wire.send_msg(b"Q", b"ROLLBACK\x00")
        rb_msgs = wire.read_until_ready()
        h.check(not _wire_error_fields(rb_msgs), f"wire ROLLBACK err: {rb_msgs}")
        h.check(_wire_command_tags(rb_msgs) == ["ROLLBACK"], f"wire ROLLBACK cmd: {rb_msgs}")
        h.check(_wire_ready_status(h, rb_msgs) == "I", f"wire ROLLBACK ready != I: {rb_msgs}")

        # Release named prepared statements on wire connection cleanly
        wire.send_msg(b"C", build_close("S", "w_upd13"))
        wire.send_msg(b"C", build_close("S", "w_dup"))
        wire.send_msg(b"C", build_close("S", "w_sel_fail"))
        wire.send_msg(b"S", b"")
        close_msgs = wire.read_until_ready()
        h.check(not _wire_error_fields(close_msgs), f"wire Close stmts err: {close_msgs}")
        h.check(_wire_ready_status(h, close_msgs) == "I", f"wire Close stmts ready: {close_msgs}")

        wire.send_msg(b"Q", b"SELECT id, v FROM public.t ORDER BY id\x00")
        ok_ord_msgs = wire.read_until_ready()
        h.check(not _wire_error_fields(ok_ord_msgs), f"wire ok ordered err: {ok_ord_msgs}")
        h.check(_wire_ready_status(h, ok_ord_msgs) == "I", f"wire ok ordered ready: {ok_ord_msgs}")
        ok_ord_rows = [parse_data_row(body) for tag, body in ok_ord_msgs if tag == b"D"]
        h.check(ok_ord_rows == [[b"1", b"10"]], f"wire ok ordered rows: {ok_ord_rows}")

        wire.send_msg(b"Q", b"SELECT v FROM public.t WHERE id = 1\x00")
        ok_msgs = wire.read_until_ready()
        h.check(not _wire_error_fields(ok_msgs), f"wire ok err: {ok_msgs}")
        h.check(_wire_command_tags(ok_msgs) == ["SELECT 1"], f"wire ok cmd tags: {ok_msgs}")
        h.check(_wire_ready_status(h, ok_msgs) == "I", f"wire ok ready: {ok_msgs}")
        row_descs = [parse_row_desc(body) for tag, body in ok_msgs if tag == b"T"]
        ok_rows = [parse_data_row(body) for tag, body in ok_msgs if tag == b"D"]
        h.check(len(row_descs) == 1 and len(row_descs[0]) == 1, f"wire ok row_descs: {row_descs}")
        wire_v_field = row_descs[0][0]
        h.check(
            wire_v_field["name"] == "v"
            and wire_v_field["oid"] == OID_INT4
            and wire_v_field["size"] == 4
            and wire_v_field["format"] == 0,
            f"wire ok field meta: {wire_v_field}",
        )
        h.check(ok_rows == [[b"10"]], f"wire ok rows: {ok_rows}")

        wire.send_msg(b"Q", b"SHOW TimeZone\x00")
        tz_after_msgs = wire.read_until_ready()
        tz_after_rows = [parse_data_row(body) for tag, body in tz_after_msgs if tag == b"D"]
        pg_tz_after = tz_after_rows[0][0].decode("utf-8", errors="replace") if tz_after_rows and tz_after_rows[0][0] else ""
        h.check(pg_tz_after == orig_pg_tz, f"wire PG timezone crosstalk: {pg_tz_after} vs {orig_pg_tz}")

        my_after_ordered = h.mysql_read_ordered_rows(mysql, h.db_d, "t")
        my_after_val, my_after_obs = _read_mysql_v(h, mysql, h.db_d, "t")
        my_after_prep_val, my_after_prep_obs = _read_mysql_v_prepared(h, mysql, h.db_d, "t")
        sentinel_ordered = h.mysql_read_ordered_rows(mysql, h.db_e, "t")
        h.check(
            my_after_ordered["rows"] == [["1", "10"]]
            and my_after_val == 10
            and my_after_prep_val == 10
            and sentinel_ordered["rows"] == [["1", "90"]],
            f"wire MySQL after rollback: {my_after_ordered}, {my_after_obs}, {my_after_prep_obs}, {sentinel_ordered}",
        )
        _restore_mysql_tz(h, mysql, orig_tz)
        h.record_stage(
            cid,
            "stage5_rollback_and_recover",
            "dual",
            {
                "rollback_cmd": "ROLLBACK",
                "rollback_ready": _wire_ready_status(h, rb_msgs),
                "pg_timezone_unchanged": pg_tz_after,
                "pg_recovered_ordered": [["1", "10"]],
                "pg_recovered_row_desc": wire_v_field,
                "mysql_after_ordered": my_after_ordered,
                "mysql_after_com_query": my_after_obs,
                "mysql_after_com_stmt": my_after_prep_obs,
                "sentinel_e_ordered": sentinel_ordered,
                "mysql_restored_time_zone": orig_tz,
            },
            capability=CAPABILITY,
        )

        # Stage 6: Independent fresh observers verify before restore, then restore and re-verify
        indep_rolled_back = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.reset_business_rows(mysql, d_val=10, e_val=90)
        indep_restored = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.record_stage(
            cid,
            "stage6_independent_observer_and_restore",
            "dual",
            {"rolled_back_snapshot": indep_rolled_back, "restored_snapshot": indep_restored},
            capability=CAPABILITY,
        )

        ref_diff = _compare_with_references(
            h,
            cid,
            pg_ref,
            my_ref,
            local_update_cmd="UPDATE 1",
            local_rollback_cmd="ROLLBACK",
            local_first_sqlstate=first_error["sqlstate"],
            local_simple_25p02=simple_fail_errs[0].get("C", ""),
            local_ext_25p02=sel_fail_errs[0].get("C", ""),
            local_pg_field=wire_v_field,
            local_my_com_query_col=my_after_obs["column_meta"],
            local_my_com_stmt_col=my_after_prep_obs["column_meta"],
        )

        h.record_case(
            cid,
            {
                "protocol": label,
                "first_error": first_error,
                "simple_25P02_error": simple_fail_errs[0],
                "extended_25P02_error": sel_fail_errs[0],
                "standalone_sync1_tags": _wire_msg_tags(sync_msgs_1),
                "standalone_sync1_ready": _wire_ready_status(h, sync_msgs_1),
                "standalone_sync2_tags": _wire_msg_tags(sync_msgs_2),
                "standalone_sync2_ready": _wire_ready_status(h, sync_msgs_2),
                "rollback_ready": _wire_ready_status(h, rb_msgs),
                "recovered_row_desc": wire_v_field,
                "recovered_value": 10,
                "mysql_stages": [my_stage1, my_stage2, my_stage3, my_stage4],
                "mysql_after_rollback": my_after_obs,
                "mysql_after_rollback_prepared": my_after_prep_obs,
                "sentinel_e": sentinel_ordered,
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
        if orig_tz:
            try:
                _restore_mysql_tz(h, mysql, orig_tz)
            except Exception:
                pass
        try:
            wire.send_msg(b"Q", b"ROLLBACK\x00")
            wire.read_until_ready()
        except Exception:
            pass
        h.close_pg_wire(wire)
        h.close_mysql(mysql)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_05_pg_failed",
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
            business_case_ids.append(
                _run_libpq_failed_path(
                    h,
                    mode_name,
                    extra_params,
                    pg_ref_results,
                    my_ref_results,
                    both_refs_replayed,
                    both_refs_exact,
                )
            )

        for proto_ver, label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
            business_case_ids.append(
                _run_raw_extended_sync_path(
                    h,
                    proto_ver,
                    label,
                    pg_ref_results,
                    my_ref_results,
                    both_refs_replayed,
                    both_refs_exact,
                )
            )

        # Independent fresh connections verify zero uncommitted residue before fixture DROP
        final_clean = _verify_independent_observers(h, expected_d=10, expected_e=90)
        h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "pg_failed_independent_verify",
            final_clean,
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )


if __name__ == "__main__":
    main()
