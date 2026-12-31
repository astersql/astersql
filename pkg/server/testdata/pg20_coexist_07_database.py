# Copyright 2026 AsterSQL.
"""Task 7: Database switching and object identity isolation across PG and MySQL.

Verifies over real dual-entry TCP listeners (system libpq + real MySQL wire):
- Unique DB D (t.v = 10) and sentinel DB E (t.v = 90) share the same AsterSQL Server.
- Bidirectional read/write + catalog/column-origin checks prove PG `public.t` maps to
  MySQL `D.t` while `E.t` remains an untouched sentinel.
- PG A connects with `dbname=D` and NEVER sends `USE`.
- Forward M->A->M sequence: MySQL M executes `USE D` -> `USE E` -> `COM_INIT_DB D`.
  At EVERY step M checks `DATABASE()`, unqualified `t` (COM_QUERY + COM_STMT), and
  qualified `D.t`/`E.t` with full ColumnDefinition41 origin checks; PG A checks
  `PQdb`, `current_catalog`, `current_database()`, `current_schema()`, `public.t`,
  unqualified `t`, `PQexecParams` (text & binary), and reused named prepared statements
  (text & binary) with full RowDescription column-origin (`table` OID & `attribute`) checks.
- Reverse A->M->A interleaving: A reads -> M `USE E` -> A reads -> M `COM_INIT_DB D` ->
  A reads, reusing PG prepared statements across M's database switches.
- Error boundary: M `COM_INIT_DB` to nonexistent DB returns MySQL 1049/42000 while M
  preserves its previous active DB (tested from both D and E), PG A remains isolated
  in D, and subsequent valid `COM_INIT_DB` / `USE` switches succeed cleanly.
- Real differential replay against PostgreSQL reference (`PG18_REFERENCE_DSN`) and
  MySQL reference (`MYSQL8_REFERENCE_HOST`/`PORT`) using dedicated ephemeral objects
  dropped and verified absent in `finally`.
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

CAPABILITY = "SESSION-IDENTITY.database_switch_and_object_isolation"
OID_NAME = 19


def _assert_pg_int4_field(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_name: str,
    expected_format: int,
    *,
    expected_table: int | None = None,
    expected_attribute: int | None = 2,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}expected PGRES_TUPLES_OK: {obs}")
    h.check(len(obs["fields"]) == 1, f"{prefix}expected 1 PG field: {obs['fields']}")
    f = pg_field_meta(obs)[0]
    h.check(f["name"] == expected_name, f"{prefix}PG field name mismatch: {f}")
    h.check(f["oid"] == OID_INT4, f"{prefix}PG field oid mismatch: {f}")
    h.check(f["size"] == 4, f"{prefix}PG field size mismatch: {f}")
    h.check(f["mod"] == -1, f"{prefix}PG field mod mismatch: {f}")
    h.check(f["format"] == expected_format, f"{prefix}PG field format mismatch: {f}")
    h.check(f["table"] > 0, f"{prefix}PG table column must carry non-zero table OID: {f}")
    if expected_table is not None:
        h.check(
            f["table"] == expected_table,
            f"{prefix}PG table OID drifted: expected={expected_table}, got={f}",
        )
    if expected_attribute is not None:
        h.check(
            f["attribute"] == expected_attribute,
            f"{prefix}PG attribute num mismatch: expected={expected_attribute}, got={f}",
        )
    return f


def _assert_pg_identity_fields(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_count: int,
    context: str = "",
) -> list[dict[str, Any]]:
    prefix = f"[{context}] " if context else ""
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{prefix}expected PGRES_TUPLES_OK: {obs}")
    fields = pg_field_meta(obs)
    h.check(len(fields) == expected_count, f"{prefix}expected {expected_count} fields: {fields}")
    for f in fields:
        h.check(f["oid"] == OID_NAME, f"{prefix}identity field must be name OID(19): {f}")
        h.check(f["size"] == 64, f"{prefix}identity field size must be 64: {f}")
        h.check(f["mod"] == -1, f"{prefix}identity field mod must be -1: {f}")
        h.check(f["format"] == 0, f"{prefix}identity field format must be text(0): {f}")
        h.check(f["table"] == 0, f"{prefix}identity expr table OID must be 0: {f}")
        h.check(f["attribute"] == 0, f"{prefix}identity expr attribute must be 0: {f}")
    return fields


def _assert_mysql_v_col(
    h: CoexistHarness,
    res: dict[str, Any],
    expected_schema: str,
    *,
    expected_table: str = "t",
    expected_name: str = "v",
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(bool(res["ok"]), f"{prefix}MySQL query failed: {res}")
    h.check(res["warnings"] == 0, f"{prefix}unexpected MySQL warnings: {res}")
    cols = mysql_col_meta(res)
    h.check(len(cols) == 1, f"{prefix}expected 1 MySQL column: {cols}")
    c = cols[0]
    h.check(c["catalog"] == "def", f"{prefix}MySQL catalog mismatch: {c}")
    h.check(c["schema"] == expected_schema, f"{prefix}MySQL schema mismatch: expected={expected_schema}, got={c}")
    h.check(c["table"] == expected_table, f"{prefix}MySQL table mismatch: {c}")
    h.check(c["org_table"] == expected_table, f"{prefix}MySQL org_table mismatch: {c}")
    h.check(c["name"] == expected_name, f"{prefix}MySQL name mismatch: {c}")
    h.check(c["org_name"] == expected_name, f"{prefix}MySQL org_name mismatch: {c}")
    h.check(c["type_code"] == MYSQL_TYPE_LONG, f"{prefix}MySQL type_code mismatch: {c}")
    h.check(c["charset"] == 63, f"{prefix}MySQL charset mismatch: {c}")
    h.check(c["decimals"] == 0, f"{prefix}MySQL decimals mismatch: {c}")
    h.check(c["length"] > 0, f"{prefix}MySQL length mismatch: {c}")
    return c


def _assert_mysql_ordered_t(
    h: CoexistHarness,
    my_m: MysqlWireClient,
    db_name: str,
    expected_v: str,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    ordered = h.mysql_read_ordered_rows(my_m, db_name, "t")
    h.check(ordered["rows"] == [["1", expected_v]], f"{prefix}ordered {db_name}.t mismatch: {ordered}")
    h.check(ordered["warnings"] == 0, f"{prefix}ordered {db_name}.t warnings: {ordered}")
    h.check(len(ordered["columns"]) == 2, f"{prefix}ordered {db_name}.t col count: {ordered}")
    for idx, exp_name in enumerate(("id", "v")):
        col = ordered["columns"][idx]
        h.check(col["catalog"] == "def", f"{prefix}ordered col[{idx}] catalog: {col}")
        h.check(col["schema"] == db_name, f"{prefix}ordered col[{idx}] schema: {col}")
        h.check(col["table"] == "t" and col["org_table"] == "t", f"{prefix}ordered col[{idx}] table: {col}")
        h.check(col["name"] == exp_name and col["org_name"] == exp_name, f"{prefix}ordered col[{idx}] name: {col}")
        h.check(col["type_code"] == MYSQL_TYPE_LONG, f"{prefix}ordered col[{idx}] type_code: {col}")
    return ordered


def _assert_pg_identity(
    h: CoexistHarness,
    pg_a: Any,
    expected_db: str,
    expected_v: str,
    cat_stmt: str,
    val_stmt: str,
    expected_table_oid: int,
    expected_val_desc_field: dict[str, Any],
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(h.pq.db(pg_a) == expected_db, f"{prefix}PQdb mismatch: {h.pq.db(pg_a)} != {expected_db}")
    h.check(h.pg_tx_status(pg_a) == "I", f"{prefix}PG tx_status not idle: {h.pg_tx_status(pg_a)}")

    # 1. Simple current_catalog + current_database() + current_schema()
    ident_simple = h.pg_exec_ok(
        pg_a, "SELECT current_catalog, current_database(), current_schema()"
    )
    ident_fields = _assert_pg_identity_fields(h, ident_simple, 3, context=f"{context}.ident_simple")
    h.check(
        ident_simple["rows_text"] == [[expected_db, expected_db, "public"]],
        f"{prefix}PG identity simple mismatch: {ident_simple}",
    )

    # 2. Simple ordered public.t with full column origin checks
    ordered_pub = h.pg_read_ordered_rows(pg_a, "public.t")
    h.check(
        ordered_pub["rows_text"] == [["1", expected_v]],
        f"{prefix}PG public.t ordered mismatch: {ordered_pub}",
    )
    h.check(len(ordered_pub["fields"]) == 2, f"{prefix}PG public.t field count: {ordered_pub}")
    h.check(
        [f["name"] for f in ordered_pub["fields"]] == ["id", "v"]
        and [f["oid"] for f in ordered_pub["fields"]] == [OID_INT4, OID_INT4]
        and [f["size"] for f in ordered_pub["fields"]] == [4, 4]
        and [f["table"] for f in ordered_pub["fields"]] == [expected_table_oid, expected_table_oid]
        and [f["attribute"] for f in ordered_pub["fields"]] == [1, 2],
        f"{prefix}PG public.t ordered metadata mismatch: {ordered_pub['fields']}",
    )

    # 3. Simple qualified & unqualified reads proving identical table OID origin
    val_simple = h.pg_exec_ok(pg_a, "SELECT v FROM public.t WHERE id = 1")
    val_simple_meta = _assert_pg_int4_field(
        h, val_simple, "v", 0, expected_table=expected_table_oid, expected_attribute=2, context=f"{context}.val_simple"
    )
    h.check(val_simple["rows_text"] == [[expected_v]], f"{prefix}PG val_simple: {val_simple}")

    unqual_simple = h.pg_exec_ok(pg_a, "SELECT v FROM t WHERE id = 1")
    unqual_meta = _assert_pg_int4_field(
        h, unqual_simple, "v", 0, expected_table=expected_table_oid, expected_attribute=2, context=f"{context}.unqual_simple"
    )
    h.check(unqual_simple["rows_text"] == [[expected_v]], f"{prefix}PG unqual_simple: {unqual_simple}")

    # 4. Extended PQexecParams (text + binary)
    expected_bin_hex = struct.pack("!i", int(expected_v)).hex()
    val_params_txt = h.pg_exec_params(
        pg_a,
        "SELECT v FROM public.t WHERE id = $1::int4",
        param_types=[OID_INT4],
        param_values=["1"],
        param_formats=[0],
        result_format=0,
    )
    val_params_txt_meta = _assert_pg_int4_field(
        h, val_params_txt, "v", 0, expected_table=expected_table_oid, expected_attribute=2, context=f"{context}.params_txt"
    )
    h.check(val_params_txt["rows_text"] == [[expected_v]], f"{prefix}PG params_txt: {val_params_txt}")

    val_params_bin = h.pg_exec_params(
        pg_a,
        "SELECT v FROM public.t WHERE id = $1::int4",
        param_types=[OID_INT4],
        param_values=[struct.pack("!i", 1)],
        param_formats=[1],
        result_format=1,
    )
    val_params_bin_meta = _assert_pg_int4_field(
        h, val_params_bin, "v", 1, expected_table=expected_table_oid, expected_attribute=2, context=f"{context}.params_bin"
    )
    h.check(val_params_bin["rows"] == [[expected_bin_hex]], f"{prefix}PG params_bin: {val_params_bin}")

    # 5. Reused named prepared statements (identity + value text & binary)
    cat_prep = h.pg_exec_prepared(pg_a, cat_stmt, result_format=0)
    cat_prep_fields = _assert_pg_identity_fields(h, cat_prep, 2, context=f"{context}.cat_prep")
    h.check(
        cat_prep["rows_text"] == [[expected_db, "public"]],
        f"{prefix}PG cat_prep mismatch: {cat_prep}",
    )

    val_prep_txt = h.pg_exec_prepared(
        pg_a, val_stmt, param_values=["1"], param_formats=[0], result_format=0
    )
    val_prep_txt_meta = _assert_pg_int4_field(
        h, val_prep_txt, "v", 0, expected_table=expected_table_oid, expected_attribute=2, context=f"{context}.val_prep_txt"
    )
    h.check(val_prep_txt["rows_text"] == [[expected_v]], f"{prefix}PG val_prep_txt: {val_prep_txt}")
    for key in ("name", "oid", "size", "mod", "table", "attribute"):
        h.check(
            val_prep_txt_meta[key] == expected_val_desc_field[key],
            f"{prefix}PG val_prep_txt meta '{key}' != describe: {val_prep_txt_meta} vs {expected_val_desc_field}",
        )

    val_prep_bin = h.pg_exec_prepared(
        pg_a, val_stmt, param_values=[struct.pack("!i", 1)], param_formats=[1], result_format=1
    )
    val_prep_bin_meta = _assert_pg_int4_field(
        h, val_prep_bin, "v", 1, expected_table=expected_table_oid, expected_attribute=2, context=f"{context}.val_prep_bin"
    )
    h.check(val_prep_bin["rows"] == [[expected_bin_hex]], f"{prefix}PG val_prep_bin: {val_prep_bin}")

    return {
        "pq_db": h.pq.db(pg_a),
        "tx_status": h.pg_tx_status(pg_a),
        "ident_simple": {"rows": ident_simple["rows_text"], "fields": ident_fields},
        "ordered_public_t": ordered_pub,
        "val_simple": {
            "rows": val_simple["rows_text"],
            "raw_hex": val_simple["rows"][0][0],
            "command": val_simple["command"],
            "field": val_simple_meta,
        },
        "unqual_simple": {
            "rows": unqual_simple["rows_text"],
            "field": unqual_meta,
        },
        "val_params_text": {
            "rows": val_params_txt["rows_text"],
            "raw_hex": val_params_txt["rows"][0][0],
            "field": val_params_txt_meta,
        },
        "val_params_binary": {
            "rows_hex": val_params_bin["rows"],
            "field": val_params_bin_meta,
        },
        "cat_prepared": {"rows": cat_prep["rows_text"], "fields": cat_prep_fields},
        "val_prepared_text": {
            "rows": val_prep_txt["rows_text"],
            "field": val_prep_txt_meta,
        },
        "val_prepared_binary": {
            "rows_hex": val_prep_bin["rows"],
            "field": val_prep_bin_meta,
        },
    }


def _assert_mysql_identity(
    h: CoexistHarness,
    my_m: MysqlWireClient,
    expected_db: str,
    expected_v: str,
    *,
    db_d: str,
    db_e: str,
    expected_d_v: str = "10",
    expected_e_v: str = "90",
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    db_res = h.mysql_ok(my_m, "SELECT DATABASE()")
    h.check(db_res["rows"] == [[expected_db]], f"{prefix}MySQL DATABASE() mismatch: {expected_db} vs {db_res}")
    h.check(db_res["warnings"] == 0, f"{prefix}MySQL DATABASE() warnings: {db_res}")
    db_col = mysql_col_meta(db_res)[0]

    plain = h.mysql_ok(my_m, "SELECT v FROM t WHERE id = 1")
    plain_col = _assert_mysql_v_col(h, plain, expected_db, context=f"{context}.plain")
    h.check(plain["rows"] == [[expected_v]], f"{prefix}MySQL unqualified t mismatch: {expected_v} vs {plain}")

    prep = my_m.stmt_prepare("SELECT v FROM t WHERE id = ?")
    h.check(
        bool(prep["ok"]) and prep["num_params"] == 1 and prep["num_columns"] == 1,
        f"{prefix}MySQL stmt_prepare failed: {prep}",
    )
    stmt_id = prep["stmt_id"]
    try:
        exec_p = my_m.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
        prep_col = _assert_mysql_v_col(h, exec_p, expected_db, context=f"{context}.prepared")
        h.check(exec_p["rows"] == [[expected_v]], f"{prefix}MySQL prepared t mismatch: {expected_v} vs {exec_p}")
        prep_obs = {
            "stmt_id": stmt_id,
            "rows": exec_p["rows"],
            "warnings": exec_p["warnings"],
            "status_flags": exec_p["status_flags"],
            "column": prep_col,
        }
    finally:
        my_m.stmt_close(stmt_id)

    # Simultaneously read qualified D.t and E.t at every step to prove explicit qualification
    # and sentinel stability independent of current default DB.
    qual_d = _assert_mysql_ordered_t(h, my_m, db_d, expected_d_v, context=f"{context}.qual_d")
    qual_e = _assert_mysql_ordered_t(h, my_m, db_e, expected_e_v, context=f"{context}.qual_e")

    return {
        "database": db_res["rows"][0][0],
        "database_column": db_col,
        "database_status_flags": db_res["status_flags"],
        "unqualified_plain": {
            "rows": plain["rows"],
            "warnings": plain["warnings"],
            "status_flags": plain["status_flags"],
            "column": plain_col,
        },
        "unqualified_prepared": prep_obs,
        "qualified_d_ordered": qual_d,
        "qualified_e_ordered": qual_e,
    }


def _verify_mapping_and_bidirectional_rw(
    h: CoexistHarness,
    pg_a: Any,
    my_m: MysqlWireClient,
    mode_name: str,
) -> tuple[int, dict[str, Any]]:
    """Verify full session context, catalog mapping, and bidirectional RW proving public.t == D.t."""
    pg_ctx = h.capture_pg_session_context(pg_a)
    my_ctx = h.capture_mysql_session_context(my_m)

    h.check(pg_ctx["db"] == h.db_d, f"PG db mismatch: {pg_ctx}")
    h.check(pg_ctx["current_database"] == h.db_d, f"PG current_database mismatch: {pg_ctx}")
    h.check(pg_ctx["current_schema"] == "public", f"PG current_schema mismatch: {pg_ctx}")
    h.check(pg_ctx["protocol_version"] >= 3, f"PG protocol_version: {pg_ctx}")
    h.check(pg_ctx["tx_status"] == "I", f"PG initial tx_status: {pg_ctx}")
    h.check(pg_ctx["transaction_isolation"] == "read committed", f"PG iso: {pg_ctx}")
    h.check(my_ctx["database"] == h.db_d, f"MySQL initial db mismatch: {my_ctx}")
    h.check(my_ctx["transaction_isolation"] == "READ-COMMITTED", f"MySQL iso: {my_ctx}")
    h.check(my_ctx["autocommit"] == "1", f"MySQL autocommit: {my_ctx}")

    my_cat = h.mysql_ok(
        my_m,
        "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
        f"WHERE TABLE_SCHEMA IN ('{h.db_d}', '{h.db_e}') AND TABLE_NAME = 't' "
        "ORDER BY TABLE_SCHEMA",
    )
    h.check(
        my_cat["rows"] == sorted([[h.db_d, "t"], [h.db_e, "t"]]),
        f"MySQL catalog mapping mismatch: {my_cat}",
    )

    pg_init = h.pg_read_ordered_rows(pg_a, "public.t")
    h.check(pg_init["rows_text"] == [["1", "10"]], f"PG init public.t: {pg_init}")
    table_oid = pg_init["fields"][1]["table"]
    h.check(table_oid > 0, f"PG public.t table OID must be > 0: {pg_init['fields']}")

    my_d_init = _assert_mysql_ordered_t(h, my_m, h.db_d, "10", context=f"{mode_name}.init_d")
    my_e_init = _assert_mysql_ordered_t(h, my_m, h.db_e, "90", context=f"{mode_name}.init_e")

    # Bidirectional RW proof: PG writes public.t (10 -> 12), MySQL observes D.t == 12 & E.t == 90;
    # MySQL (in DB D) writes unqualified t (12 -> 10), PG observes public.t == 10 & E.t == 90.
    pg_upd = h.pg_exec_ok(pg_a, "UPDATE public.t SET v = 12 WHERE id = 1")
    h.check(pg_upd["command"] == "UPDATE 1" and pg_upd["cmd_tuples"] == "1", f"PG bidir upd: {pg_upd}")
    my_d_after_pg = _assert_mysql_ordered_t(h, my_m, h.db_d, "12", context=f"{mode_name}.bidir_d12")
    my_e_after_pg = _assert_mysql_ordered_t(h, my_m, h.db_e, "90", context=f"{mode_name}.bidir_e90")

    my_upd = h.mysql_ok(my_m, "UPDATE t SET v = 10 WHERE id = 1")
    h.check(my_upd["affected_rows"] == 1, f"MySQL bidir restore upd: {my_upd}")
    pg_after_my = h.pg_read_ordered_rows(pg_a, "public.t")
    h.check(pg_after_my["rows_text"] == [["1", "10"]], f"PG bidir restore read: {pg_after_my}")
    my_e_after_my = _assert_mysql_ordered_t(h, my_m, h.db_e, "90", context=f"{mode_name}.bidir_e90_final")

    return table_oid, {
        "mode": mode_name,
        "server_pid": h.server_pid,
        "pg_port": h.pg_port,
        "mysql_port": h.mysql_port,
        "pg_session": pg_ctx,
        "mysql_session": my_ctx,
        "mysql_catalog_rows": my_cat["rows"],
        "pg_table_oid": table_oid,
        "pg_init_ordered": pg_init,
        "mysql_d_init_ordered": my_d_init,
        "mysql_e_init_ordered": my_e_init,
        "bidirectional_rw_proof": {
            "pg_update_cmd": pg_upd["command"],
            "mysql_d_observed_12": my_d_after_pg["rows"],
            "mysql_e_sentinel_after_pg": my_e_after_pg["rows"],
            "mysql_restore_affected_rows": my_upd["affected_rows"],
            "pg_observed_10": pg_after_my["rows_text"],
            "mysql_e_sentinel_after_mysql": my_e_after_my["rows"],
        },
    }


def _collect_wire_describe_evidence(h: CoexistHarness) -> None:
    """Capture raw PG wire ParameterDescription and RowDescription across v3.0 and v3.2."""
    for proto_ver, label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
        wire = h.open_pg_wire(dbname=h.db_d, version=proto_ver)
        try:
            wire.send_msg(
                b"P",
                build_parse(
                    "w_t7_cat",
                    "SELECT current_catalog, current_database(), current_schema()",
                    [],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_t7_cat"))
            wire.send_msg(
                b"P",
                build_parse(
                    "w_t7_val",
                    "SELECT v FROM public.t WHERE id = $1::int4",
                    [OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_t7_val"))
            wire.send_msg(b"C", build_close("S", "w_t7_cat"))
            wire.send_msg(b"C", build_close("S", "w_t7_val"))
            wire.send_msg(b"S", b"")
            msgs = wire.read_until_ready()
            h.check(bool(msgs) and msgs[-1] == (b"Z", b"I"), f"wire describe Z ({label}): {msgs}")
            h.check(not any(tag == b"E" for tag, _ in msgs), f"wire describe err ({label}): {msgs}")

            param_descs = [parse_param_desc(body) for tag, body in msgs if tag == b"t"]
            row_descs = [parse_row_desc(body) for tag, body in msgs if tag == b"T"]
            h.check(param_descs == [[], [OID_INT4]], f"wire param_descs ({label}): {param_descs}")
            h.check(len(row_descs) == 2, f"wire row_descs count ({label}): {row_descs}")
            cat_rd, val_rd = row_descs
            h.check(len(cat_rd) == 3, f"wire cat row_desc len ({label}): {cat_rd}")
            for col in cat_rd:
                h.check(
                    col["oid"] == OID_NAME and col["size"] == 64 and col["mod"] == -1,
                    f"wire cat col ({label}): {col}",
                )
            h.check(len(val_rd) == 1, f"wire val row_desc len ({label}): {val_rd}")
            h.check(
                val_rd[0]["name"] == "v"
                and val_rd[0]["oid"] == OID_INT4
                and val_rd[0]["size"] == 4
                and val_rd[0]["mod"] == -1
                and val_rd[0]["table"] > 0
                and val_rd[0]["attribute"] == 2,
                f"wire val col ({label}): {val_rd[0]}",
            )

            h.record_case(
                f"t7_wire_describe_{label}",
                {
                    "protocol": label,
                    "param_descs": param_descs,
                    "cat_row_desc": cat_rd,
                    "val_row_desc": val_rd,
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
    """Replay PG identity & qualified/unqualified object resolution on real PG reference."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    ref_table = f"pg20_ref_t7_{h.server_pid}_{h.pg_port}"
    created = False
    try:
        h.pg_exec_ok(
            pg_ref,
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
        )
        iso = h.pg_exec_ok(pg_ref, "SHOW transaction_isolation")["rows_text"][0][0]
        h.check(iso == "read committed", f"PG ref iso mismatch: {iso}")

        h.pg_exec_ok(pg_ref, f"CREATE TABLE public.{ref_table} (id INT PRIMARY KEY, v INT)")
        created = True
        h.pg_exec_ok(pg_ref, f"INSERT INTO public.{ref_table} VALUES (1, 10)")

        ref_db = h.pq.db(pg_ref)
        ident = h.pg_exec_ok(
            pg_ref, "SELECT current_catalog, current_database(), current_schema()"
        )
        ident_fields = _assert_pg_identity_fields(h, ident, 3, context="pg_ref.ident")
        h.check(
            ident["rows_text"] == [[ref_db, ref_db, "public"]],
            f"PG ref ident rows: {ident}",
        )

        pub_sel = h.pg_exec_ok(pg_ref, f"SELECT v FROM public.{ref_table} WHERE id = 1")
        pub_field = _assert_pg_int4_field(h, pub_sel, "v", 0, expected_attribute=2, context="pg_ref.pub")
        h.check(pub_sel["rows_text"] == [["10"]], f"PG ref pub_sel: {pub_sel}")

        unqual_sel = h.pg_exec_ok(pg_ref, f"SELECT v FROM {ref_table} WHERE id = 1")
        unqual_field = _assert_pg_int4_field(
            h, unqual_sel, "v", 0, expected_table=pub_field["table"], expected_attribute=2, context="pg_ref.unqual"
        )
        h.check(unqual_sel["rows_text"] == [["10"]], f"PG ref unqual_sel: {unqual_sel}")

        # Prepared + Describe + Binary exec replay on PG reference
        h.check(
            h.pg_prepare(pg_ref, "t7_ref_cat", "SELECT current_catalog, current_schema()")["status"]
            == PGRES_COMMAND_OK,
            "PG ref prepare cat",
        )
        h.check(
            h.pg_prepare(
                pg_ref,
                "t7_ref_val",
                f"SELECT v FROM public.{ref_table} WHERE id = $1::int4",
                param_types=[OID_INT4],
            )["status"]
            == PGRES_COMMAND_OK,
            "PG ref prepare val",
        )
        desc_val = h.pg_describe_prepared(pg_ref, "t7_ref_val")
        h.check(desc_val["status"] == PGRES_COMMAND_OK and len(desc_val["fields"]) == 1, f"PG ref desc_val: {desc_val}")
        desc_val_field = pg_field_meta(desc_val)[0]

        cat_exec = h.pg_exec_prepared(pg_ref, "t7_ref_cat", result_format=0)
        cat_exec_fields = _assert_pg_identity_fields(h, cat_exec, 2, context="pg_ref.cat_exec")
        h.check(cat_exec["rows_text"] == [[ref_db, "public"]], f"PG ref cat_exec: {cat_exec}")

        val_exec_bin = h.pg_exec_prepared(
            pg_ref, "t7_ref_val", param_values=[struct.pack("!i", 1)], param_formats=[1], result_format=1
        )
        val_exec_bin_field = _assert_pg_int4_field(
            h, val_exec_bin, "v", 1, expected_table=pub_field["table"], expected_attribute=2, context="pg_ref.val_bin"
        )
        h.check(
            val_exec_bin["rows"] == [[struct.pack("!i", 10).hex()]],
            f"PG ref val_exec_bin: {val_exec_bin}",
        )

        exact_pg = h.mark_pg_reference_replayed("t7_pg_reference_replay")
        results = {
            "table": ref_table,
            "database": ref_db,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": exact_pg,
            "ident_fields": ident_fields,
            "ident_rows": ident["rows_text"],
            "pub_field": pub_field,
            "unqual_field": unqual_field,
            "describe_val_field": desc_val_field,
            "cat_prepared_fields": cat_exec_fields,
            "val_prepared_bin_field": val_exec_bin_field,
            "val_prepared_bin_hex": val_exec_bin["rows"][0][0],
        }
        h.record_stage(
            "t7_reference",
            "pg_identity_replay",
            "pg",
            results,
            capability=CAPABILITY,
        )
        return results, exact_pg
    finally:
        for stmt in ("t7_ref_cat", "t7_ref_val"):
            try:
                h.pg_exec(pg_ref, f"DEALLOCATE {stmt}")
            except Exception:
                pass
        if created:
            try:
                h.pg_exec_ok(pg_ref, f"DROP TABLE IF EXISTS public.{ref_table}")
                chk = h.pg_exec_ok(
                    pg_ref,
                    f"SELECT tablename FROM pg_tables WHERE schemaname = 'public' AND tablename = '{ref_table}'",
                )
                if chk["rows_text"]:
                    h.cleanup_errors.append(f"pg_ref table still exists: {ref_table}")
            except Exception as err:
                h.cleanup_errors.append(f"pg_ref cleanup failed: {err}")
        h.close_pg(pg_ref)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay full MySQL USE / COM_INIT_DB / invalid 1049 + recovery sequence on real MySQL 8."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None

    ref_d = f"pg20_ref_t7_d_{h.server_pid}_{h.mysql_port}"
    ref_e = f"pg20_ref_t7_e_{h.server_pid}_{h.mysql_port}"
    created: list[str] = []
    try:
        h.mysql_ok(my_ref, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.mysql_ok(my_ref, "SET autocommit = 1")
        iso = h.mysql_ok(my_ref, "SELECT @@transaction_isolation, @@autocommit")
        h.check(iso["rows"] == [["READ-COMMITTED", "1"]], f"MySQL ref iso: {iso}")

        for db_name, val in ((ref_d, 10), (ref_e, 90)):
            h.mysql_ok(my_ref, f"CREATE DATABASE `{db_name}`")
            created.append(db_name)
            h.mysql_ok(my_ref, f"CREATE TABLE `{db_name}`.t (id INT PRIMARY KEY, v INT)")
            h.mysql_ok(my_ref, f"INSERT INTO `{db_name}`.t VALUES (1, {val})")

        # Forward USE D -> USE E -> COM_INIT_DB D
        h.mysql_ok(my_ref, f"USE `{ref_d}`")
        step1 = _assert_mysql_identity(
            h, my_ref, ref_d, "10", db_d=ref_d, db_e=ref_e, context="mysql_ref.use_d"
        )

        h.mysql_ok(my_ref, f"USE `{ref_e}`")
        step2 = _assert_mysql_identity(
            h, my_ref, ref_e, "90", db_d=ref_d, db_e=ref_e, context="mysql_ref.use_e"
        )

        init_d = my_ref.init_db(ref_d)
        h.check(bool(init_d["ok"]), f"MySQL ref init_db(D): {init_d}")
        step3 = _assert_mysql_identity(
            h, my_ref, ref_d, "10", db_d=ref_d, db_e=ref_e, context="mysql_ref.init_db_d"
        )

        # Invalid COM_INIT_DB from D -> 1049/42000 & preserve D -> valid COM_INIT_DB E ->
        # invalid COM_INIT_DB from E -> 1049/42000 & preserve E -> valid USE D
        bad_d = f"{ref_d}_nonexistent_coexist"
        bad_d_res = my_ref.init_db(bad_d)
        h.check(not bad_d_res["ok"], f"MySQL ref bad init_db(D) unexpectedly succeeded: {bad_d_res}")
        h.check(bad_d_res["error_code"] == 1049, f"MySQL ref bad init_db(D) code: {bad_d_res}")
        h.check(bad_d_res["sqlstate"] == "42000", f"MySQL ref bad init_db(D) sqlstate: {bad_d_res}")
        keep_d = _assert_mysql_identity(
            h, my_ref, ref_d, "10", db_d=ref_d, db_e=ref_e, context="mysql_ref.keep_d"
        )

        init_e = my_ref.init_db(ref_e)
        h.check(bool(init_e["ok"]), f"MySQL ref init_db(E) after error: {init_e}")
        step_e = _assert_mysql_identity(
            h, my_ref, ref_e, "90", db_d=ref_d, db_e=ref_e, context="mysql_ref.init_db_e"
        )

        bad_e = f"{ref_e}_nonexistent_coexist"
        bad_e_res = my_ref.init_db(bad_e)
        h.check(not bad_e_res["ok"], f"MySQL ref bad init_db(E) unexpectedly succeeded: {bad_e_res}")
        h.check(bad_e_res["error_code"] == 1049, f"MySQL ref bad init_db(E) code: {bad_e_res}")
        h.check(bad_e_res["sqlstate"] == "42000", f"MySQL ref bad init_db(E) sqlstate: {bad_e_res}")
        keep_e = _assert_mysql_identity(
            h, my_ref, ref_e, "90", db_d=ref_d, db_e=ref_e, context="mysql_ref.keep_e"
        )

        h.mysql_ok(my_ref, f"USE `{ref_d}`")
        restored_d = _assert_mysql_identity(
            h, my_ref, ref_d, "10", db_d=ref_d, db_e=ref_e, context="mysql_ref.restore_d"
        )

        h.mark_mysql_reference_replayed("t7_mysql_reference_replay")
        results = {
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "ref_d": ref_d,
            "ref_e": ref_e,
            "step1_use_d": step1,
            "step2_use_e": step2,
            "step3_init_db_d": step3,
            "bad_init_db_from_d": {
                "error_code": bad_d_res["error_code"],
                "sqlstate": bad_d_res["sqlstate"],
                "message": bad_d_res["message"],
                "status_flags": bad_d_res["status_flags"],
            },
            "preserved_d": keep_d,
            "legal_init_db_e": step_e,
            "bad_init_db_from_e": {
                "error_code": bad_e_res["error_code"],
                "sqlstate": bad_e_res["sqlstate"],
                "message": bad_e_res["message"],
                "status_flags": bad_e_res["status_flags"],
            },
            "preserved_e": keep_e,
            "restored_d": restored_d,
        }
        h.record_stage(
            "t7_reference",
            "mysql_db_switch_replay",
            "mysql",
            results,
            capability=CAPABILITY,
        )
        return results
    finally:
        for db_name in reversed(created):
            try:
                h.mysql_ok(my_ref, f"DROP DATABASE IF EXISTS `{db_name}`")
                chk = h.mysql_ok(
                    my_ref,
                    "SELECT SCHEMA_NAME FROM information_schema.schemata "
                    f"WHERE SCHEMA_NAME = '{db_name}'",
                )
                if chk["rows"]:
                    h.cleanup_errors.append(f"mysql_ref db still exists: {db_name}")
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref cleanup failed ({db_name}): {err}")
        h.close_mysql(my_ref)


def _compare_with_references(
    h: CoexistHarness,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    local_pg: dict[str, Any],
    local_my: dict[str, Any],
    *,
    local_my_err: dict[str, Any] | None = None,
    label: str = "",
) -> dict[str, Any]:
    diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
    if pg_ref is not None:
        loc_ident = local_pg["ident_simple"]["fields"]
        ref_ident = pg_ref["ident_fields"]
        h.check(len(loc_ident) == len(ref_ident) == 3, f"PG ref ident len ({label})")
        ident_name_deltas: list[dict[str, Any]] = []
        for idx, (lf, rf) in enumerate(zip(loc_ident, ref_ident)):
            for key in ("oid", "size", "mod", "format", "table", "attribute"):
                h.check(
                    lf[key] == rf[key],
                    f"PG ref ident[{idx}].{key} mismatch ({label}): local={lf} vs ref={rf}",
                )
            if lf["name"] != rf["name"]:
                ident_name_deltas.append({"idx": idx, "local": lf["name"], "ref": rf["name"]})

        loc_v = local_pg["val_simple"]["field"]
        ref_v = pg_ref["pub_field"]
        for key in ("name", "oid", "size", "mod", "format", "attribute"):
            h.check(
                loc_v[key] == ref_v[key],
                f"PG ref v.{key} mismatch ({label}): local={loc_v} vs ref={ref_v}",
            )
        h.check(loc_v["table"] > 0 and ref_v["table"] > 0, f"PG ref v.table > 0 ({label})")

        loc_v_bin = local_pg["val_prepared_binary"]["field"]
        ref_v_bin = pg_ref["val_prepared_bin_field"]
        for key in ("name", "oid", "size", "mod", "format", "attribute"):
            h.check(
                loc_v_bin[key] == ref_v_bin[key],
                f"PG ref v_bin.{key} mismatch ({label}): local={loc_v_bin} vs ref={ref_v_bin}",
            )
        h.check(
            local_pg["val_prepared_binary"]["rows_hex"] == [[pg_ref["val_prepared_bin_hex"]]],
            f"PG ref v_bin hex mismatch ({label})",
        )
        diff["pg"] = {
            "compared": True,
            "server_version_num": pg_ref["server_version_num"],
            "exact_target_180006": pg_ref["exact_target_180006"],
            "core_match": True,
            "ident_name_deltas": ident_name_deltas,
            "table_oid_delta": {"local": loc_v["table"], "ref": ref_v["table"]},
        }

    if my_ref is not None:
        loc_plain = local_my["unqualified_plain"]["column"]
        ref_plain = my_ref["step1_use_d"]["unqualified_plain"]["column"]
        loc_prep = local_my["unqualified_prepared"]["column"]
        ref_prep = my_ref["step1_use_d"]["unqualified_prepared"]["column"]
        for kind_lbl, lc, rc in (("com_query", loc_plain, ref_plain), ("com_stmt", loc_prep, ref_prep)):
            for key in ("catalog", "table", "org_table", "name", "org_name", "type_code", "charset", "decimals"):
                h.check(
                    lc[key] == rc[key],
                    f"MySQL ref {kind_lbl}.{key} mismatch ({label}): local={lc} vs ref={rc}",
                )
        err_diff: dict[str, Any] | None = None
        if local_my_err is not None:
            ref_err = my_ref["bad_init_db_from_d"]
            h.check(
                local_my_err["error_code"] == ref_err["error_code"] == 1049,
                f"MySQL ref 1049 error_code mismatch ({label}): local={local_my_err} vs ref={ref_err}",
            )
            h.check(
                local_my_err["sqlstate"] == ref_err["sqlstate"] == "42000",
                f"MySQL ref 42000 sqlstate mismatch ({label}): local={local_my_err} vs ref={ref_err}",
            )
            err_diff = {
                "error_code_match": True,
                "sqlstate_match": True,
                "local_message": local_my_err["message"],
                "ref_message": ref_err["message"],
            }
        diff["mysql"] = {
            "compared": True,
            "version": my_ref["version"],
            "core_match": True,
            "com_query_metadata_deltas": {
                k: {"local": loc_plain[k], "ref": ref_plain[k]}
                for k in ("length", "flags")
                if loc_plain[k] != ref_plain[k]
            },
            "com_stmt_metadata_deltas": {
                k: {"local": loc_prep[k], "ref": ref_prep[k]}
                for k in ("length", "flags")
                if loc_prep[k] != ref_prep[k]
            },
            "error_diff": err_diff,
        }
    return diff


def _verify_independent_final_state(
    h: CoexistHarness, expected_d: str = "10", expected_e: str = "90"
) -> dict[str, Any]:
    """Open fresh independent PG & MySQL connections to verify clean final state."""
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql(database=h.db_d)
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        pg_cat = h.pg_exec_ok(
            pg_obs, "SELECT current_catalog, current_database(), current_schema()"
        )["rows_text"]
        h.check(pg_cat == [[h.db_d, h.db_d, "public"]], f"independent PG identity: {pg_cat}")
        pg_rows = h.pg_read_ordered_rows(pg_obs, "public.t")
        h.check(pg_rows["rows_text"] == [["1", expected_d]], f"independent PG public.t: {pg_rows}")
        my_d = _assert_mysql_ordered_t(h, my_obs, h.db_d, expected_d, context="final_indep.d")
        my_e = _assert_mysql_ordered_t(h, my_obs, h.db_e, expected_e, context="final_indep.e")
        return {
            "pg_backend_pid": h.pq.backend_pid(pg_obs),
            "mysql_connection_id": my_obs.connection_id,
            "pg_identity": pg_cat,
            "pg_public_t": pg_rows,
            "mysql_d_t": my_d,
            "mysql_e_t": my_e,
        }
    finally:
        h.close_pg(pg_obs)
        h.close_mysql(my_obs)


def _run_mode_suite(
    h: CoexistHarness,
    mode_name: str,
    pg_a: Any,
    my_m: MysqlWireClient,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> list[str]:
    mode_slug = mode_name.replace(".", "_")
    table_oid, identity = _verify_mapping_and_bidirectional_rw(h, pg_a, my_m, mode_name)

    cat_stmt = f"t7_cat_{mode_slug}"
    val_stmt = f"t7_val_{mode_slug}"
    p1 = h.pg_prepare(pg_a, cat_stmt, "SELECT current_catalog, current_schema()")
    h.check(p1["status"] == PGRES_COMMAND_OK, f"prepare cat_stmt ({mode_name}): {p1}")
    d1 = h.pg_describe_prepared(pg_a, cat_stmt)
    h.check(d1["status"] == PGRES_COMMAND_OK and len(d1["fields"]) == 2, f"describe cat_stmt ({mode_name}): {d1}")

    p2 = h.pg_prepare(
        pg_a, val_stmt, "SELECT v FROM public.t WHERE id = $1::int4", param_types=[OID_INT4]
    )
    h.check(p2["status"] == PGRES_COMMAND_OK, f"prepare val_stmt ({mode_name}): {p2}")
    d2 = h.pg_describe_prepared(pg_a, val_stmt)
    h.check(d2["status"] == PGRES_COMMAND_OK and len(d2["fields"]) == 1, f"describe val_stmt ({mode_name}): {d2}")
    val_desc_field = pg_field_meta(d2)[0]
    h.check(
        val_desc_field["name"] == "v"
        and val_desc_field["oid"] == OID_INT4
        and val_desc_field["size"] == 4
        and val_desc_field["mod"] == -1
        and val_desc_field["table"] == table_oid
        and val_desc_field["attribute"] == 2,
        f"describe val_stmt field ({mode_name}): {val_desc_field}",
    )

    recorded_ids: list[str] = []
    try:
        # =====================================================================
        # 1. Forward M->A->M sequence: USE D -> USE E -> COM_INIT_DB D
        # =====================================================================
        fwd_cid = f"t7_forward_use_and_init_db_{mode_name}"
        h.record_stage(fwd_cid, "init_and_mapping", "dual", identity, capability=CAPABILITY)

        # Step 1: M USE D -> M verify -> A verify -> M re-verify (M->A->M)
        h.mysql_ok(my_m, f"USE `{h.db_d}`")
        m_step1 = _assert_mysql_identity(
            h, my_m, h.db_d, "10", db_d=h.db_d, db_e=h.db_e, context=f"{fwd_cid}.s1.m"
        )
        a_step1 = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{fwd_cid}.s1.a"
        )
        m_step1_recheck = _assert_mysql_identity(
            h, my_m, h.db_d, "10", db_d=h.db_d, db_e=h.db_e, context=f"{fwd_cid}.s1.m2"
        )
        h.record_stage(
            fwd_cid,
            "step1_m_use_d_then_a_then_m",
            "dual",
            {"mysql_before_a": m_step1, "pg_a": a_step1, "mysql_after_a": m_step1_recheck},
            capability=CAPABILITY,
        )

        # Step 2: M USE E -> M verify (90, plus D.t=10 & E.t=90) -> A verify (still D/10) -> M re-verify (E/90)
        h.mysql_ok(my_m, f"USE `{h.db_e}`")
        m_step2 = _assert_mysql_identity(
            h, my_m, h.db_e, "90", db_d=h.db_d, db_e=h.db_e, context=f"{fwd_cid}.s2.m"
        )
        a_step2 = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{fwd_cid}.s2.a"
        )
        m_step2_recheck = _assert_mysql_identity(
            h, my_m, h.db_e, "90", db_d=h.db_d, db_e=h.db_e, context=f"{fwd_cid}.s2.m2"
        )
        h.record_stage(
            fwd_cid,
            "step2_m_use_e_then_a_then_m",
            "dual",
            {"mysql_before_a": m_step2, "pg_a": a_step2, "mysql_after_a": m_step2_recheck},
            capability=CAPABILITY,
        )

        # Step 3: M COM_INIT_DB D -> M verify (D/10) -> A verify (D/10) -> M re-verify (D/10)
        init_d = my_m.init_db(h.db_d)
        h.check(bool(init_d["ok"]), f"{fwd_cid}: COM_INIT_DB D failed: {init_d}")
        m_step3 = _assert_mysql_identity(
            h, my_m, h.db_d, "10", db_d=h.db_d, db_e=h.db_e, context=f"{fwd_cid}.s3.m"
        )
        a_step3 = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{fwd_cid}.s3.a"
        )
        m_step3_recheck = _assert_mysql_identity(
            h, my_m, h.db_d, "10", db_d=h.db_d, db_e=h.db_e, context=f"{fwd_cid}.s3.m2"
        )
        h.record_stage(
            fwd_cid,
            "step3_m_init_db_d_then_a_then_m",
            "dual",
            {"init_db_ok": init_d, "mysql_before_a": m_step3, "pg_a": a_step3, "mysql_after_a": m_step3_recheck},
            capability=CAPABILITY,
        )

        fwd_diff = _compare_with_references(
            h, pg_ref, my_ref, a_step3, m_step3, label=fwd_cid
        )
        h.record_case(
            fwd_cid,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "pg_describe_val_field": val_desc_field,
                "identity": identity,
                "step1_use_d": {"mysql": m_step1, "pg": a_step1, "mysql_recheck": m_step1_recheck},
                "step2_use_e": {"mysql": m_step2, "pg": a_step2, "mysql_recheck": m_step2_recheck},
                "step3_init_db_d": {"mysql": m_step3, "pg": a_step3, "mysql_recheck": m_step3_recheck},
                "reference_diff": fwd_diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        recorded_ids.append(fwd_cid)

        # =====================================================================
        # 2. Reverse A->M->A interleaving: A reads -> M USE E -> A reads -> M COM_INIT_DB D -> A reads
        # =====================================================================
        rev_cid = f"t7_reverse_interleave_{mode_name}"
        rev_a1 = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{rev_cid}.a1"
        )
        h.record_stage(rev_cid, "step1_a_before", "pg", {"pg_a": rev_a1}, capability=CAPABILITY)

        h.mysql_ok(my_m, f"USE `{h.db_e}`")
        rev_m1 = _assert_mysql_identity(
            h, my_m, h.db_e, "90", db_d=h.db_d, db_e=h.db_e, context=f"{rev_cid}.m_use_e"
        )
        rev_a2 = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{rev_cid}.a2"
        )
        h.record_stage(
            rev_cid,
            "step2_m_use_e_then_a",
            "dual",
            {"mysql": rev_m1, "pg_a": rev_a2},
            capability=CAPABILITY,
        )

        init_d2 = my_m.init_db(h.db_d)
        h.check(bool(init_d2["ok"]), f"{rev_cid}: COM_INIT_DB D failed: {init_d2}")
        rev_m2 = _assert_mysql_identity(
            h, my_m, h.db_d, "10", db_d=h.db_d, db_e=h.db_e, context=f"{rev_cid}.m_init_d"
        )
        rev_a3 = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{rev_cid}.a3"
        )
        h.record_stage(
            rev_cid,
            "step3_m_init_db_d_then_a",
            "dual",
            {"init_db_ok": init_d2, "mysql": rev_m2, "pg_a": rev_a3},
            capability=CAPABILITY,
        )

        rev_diff = _compare_with_references(
            h, pg_ref, my_ref, rev_a3, rev_m2, label=rev_cid
        )
        h.record_case(
            rev_cid,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "a_before": rev_a1,
                "m_after_use_e": rev_m1,
                "a_during_m_e": rev_a2,
                "m_after_init_db_d": rev_m2,
                "a_after_init_db_d": rev_a3,
                "reference_diff": rev_diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        recorded_ids.append(rev_cid)

        # =====================================================================
        # 3. Error boundary: M COM_INIT_DB nonexistent DB (from D and from E) ->
        #    1049/42000, preserve active DB, PG A isolated, then valid switch & restore
        # =====================================================================
        err_cid = f"t7_invalid_init_db_isolation_{mode_name}"
        bad_db_d = f"{h.db_d}_nonexistent_coexist"
        bad_init_d = my_m.init_db(bad_db_d)
        h.check(not bad_init_d["ok"], f"{err_cid}: bad init_db from D unexpectedly succeeded: {bad_init_d}")
        h.check(bad_init_d["error_code"] == 1049, f"{err_cid}: bad init_db from D code: {bad_init_d}")
        h.check(bad_init_d["sqlstate"] == "42000", f"{err_cid}: bad init_db from D sqlstate: {bad_init_d}")
        h.check(bool(bad_init_d["message"]), f"{err_cid}: bad init_db from D empty msg: {bad_init_d}")

        m_keep_d = _assert_mysql_identity(
            h, my_m, h.db_d, "10", db_d=h.db_d, db_e=h.db_e, context=f"{err_cid}.keep_d"
        )
        a_iso_d = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{err_cid}.a_iso_d"
        )
        h.record_stage(
            err_cid,
            "bad_init_db_from_d",
            "dual",
            {
                "bad_db": bad_db_d,
                "mysql_error": {
                    "error_code": bad_init_d["error_code"],
                    "sqlstate": bad_init_d["sqlstate"],
                    "message": bad_init_d["message"],
                    "status_flags": bad_init_d["status_flags"],
                },
                "mysql_preserved_d": m_keep_d,
                "pg_isolated": a_iso_d,
            },
            capability=CAPABILITY,
        )

        # Valid COM_INIT_DB E after 1049 error
        legal_e = my_m.init_db(h.db_e)
        h.check(bool(legal_e["ok"]), f"{err_cid}: legal COM_INIT_DB E after 1049 failed: {legal_e}")
        m_switched_e = _assert_mysql_identity(
            h, my_m, h.db_e, "90", db_d=h.db_d, db_e=h.db_e, context=f"{err_cid}.legal_e"
        )
        a_iso_e = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{err_cid}.a_iso_e"
        )
        h.record_stage(
            err_cid,
            "legal_switch_to_e_after_error",
            "dual",
            {"init_db_e_ok": legal_e, "mysql": m_switched_e, "pg_isolated": a_iso_e},
            capability=CAPABILITY,
        )

        # Second invalid COM_INIT_DB while M's active DB is E -> must keep E (90), not revert to D
        bad_db_e = f"{h.db_e}_nonexistent_coexist"
        bad_init_e = my_m.init_db(bad_db_e)
        h.check(not bad_init_e["ok"], f"{err_cid}: bad init_db from E unexpectedly succeeded: {bad_init_e}")
        h.check(bad_init_e["error_code"] == 1049, f"{err_cid}: bad init_db from E code: {bad_init_e}")
        h.check(bad_init_e["sqlstate"] == "42000", f"{err_cid}: bad init_db from E sqlstate: {bad_init_e}")
        m_keep_e = _assert_mysql_identity(
            h, my_m, h.db_e, "90", db_d=h.db_d, db_e=h.db_e, context=f"{err_cid}.keep_e"
        )
        a_iso_e2 = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{err_cid}.a_iso_e2"
        )
        h.record_stage(
            err_cid,
            "bad_init_db_from_e",
            "dual",
            {
                "bad_db": bad_db_e,
                "mysql_error": {
                    "error_code": bad_init_e["error_code"],
                    "sqlstate": bad_init_e["sqlstate"],
                    "message": bad_init_e["message"],
                    "status_flags": bad_init_e["status_flags"],
                },
                "mysql_preserved_e": m_keep_e,
                "pg_isolated": a_iso_e2,
            },
            capability=CAPABILITY,
        )

        # Restore M cleanly to initial DB D via USE D
        h.mysql_ok(my_m, f"USE `{h.db_d}`")
        m_restored = _assert_mysql_identity(
            h, my_m, h.db_d, "10", db_d=h.db_d, db_e=h.db_e, context=f"{err_cid}.restore_d"
        )
        a_restored = _assert_pg_identity(
            h, pg_a, h.db_d, "10", cat_stmt, val_stmt, table_oid, val_desc_field, context=f"{err_cid}.a_restore"
        )
        h.record_stage(
            err_cid,
            "legal_restore_to_d",
            "dual",
            {"mysql_restored_d": m_restored, "pg_isolated": a_restored},
            capability=CAPABILITY,
        )

        err_diff = _compare_with_references(
            h, pg_ref, my_ref, a_restored, m_restored, local_my_err=bad_init_d, label=err_cid
        )
        h.record_case(
            err_cid,
            {
                "pg_protocol_mode": mode_name,
                "bad_db_from_d": bad_db_d,
                "mysql_error_from_d": {
                    "error_code": bad_init_d["error_code"],
                    "sqlstate": bad_init_d["sqlstate"],
                    "message": bad_init_d["message"],
                    "status_flags": bad_init_d["status_flags"],
                },
                "mysql_preserved_d": m_keep_d,
                "mysql_legal_switch_e": m_switched_e,
                "bad_db_from_e": bad_db_e,
                "mysql_error_from_e": {
                    "error_code": bad_init_e["error_code"],
                    "sqlstate": bad_init_e["sqlstate"],
                    "message": bad_init_e["message"],
                    "status_flags": bad_init_e["status_flags"],
                },
                "mysql_preserved_e": m_keep_e,
                "mysql_restored_d": m_restored,
                "pg_isolated": a_restored,
                "reference_diff": err_diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        recorded_ids.append(err_cid)
        return recorded_ids
    finally:
        for stmt in (cat_stmt, val_stmt):
            try:
                h.pg_exec_ok(pg_a, f"DEALLOCATE {stmt}")
            except Exception as err:
                h.cleanup_errors.append(f"t7_deallocate_{stmt}: {err}")


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_07_database",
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
        my_m = h.open_mysql(database=db_d)
        try:
            for mode_name, extra_params in h.protocol_modes():
                pg_a = h.open_pg(dbname=db_d, extra_params=extra_params)
                try:
                    h.configure_rc_isolation(pg_a, my_m)
                    h.reset_business_rows(my_m, d_val=10, e_val=90)
                    h.check(bool(my_m.init_db(db_d)["ok"]), f"reset init_db(D) for {mode_name}")
                    ids = _run_mode_suite(
                        h,
                        mode_name,
                        pg_a,
                        my_m,
                        pg_ref_results,
                        my_ref_results,
                        both_refs_replayed,
                        both_refs_exact,
                    )
                    business_case_ids.extend(ids)
                finally:
                    h.close_pg(pg_a)
        finally:
            try:
                init_final = my_m.init_db(db_d)
                h.check(bool(init_final["ok"]), f"final init_db(D): {init_final}")
                h.reset_business_rows(my_m, d_val=10, e_val=90)
                final_d = _assert_mysql_ordered_t(h, my_m, db_d, "10", context="final_cleanup.d")
                final_e = _assert_mysql_ordered_t(h, my_m, db_e, "90", context="final_cleanup.e")
            except Exception as err:
                h.cleanup_errors.append(f"t7_final_cleanup: {err}")
                final_d = {}
                final_e = {}
            h.close_mysql(my_m)

        indep_final = _verify_independent_final_state(h, expected_d="10", expected_e="90")
        if not h.cleanup_errors:
            h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "t7_final_cleanup_verified",
            {
                "final_d_ordered": final_d,
                "final_e_ordered": final_e,
                "independent_final_observer": indep_final,
                "business_cases_verified": business_case_ids,
            },
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
            cleanup_verified=(len(h.cleanup_errors) == 0),
        )


if __name__ == "__main__":
    main()
