# Copyright 2026 AsterSQL.
"""Task 8: TimeZone / time_zone cross-entry isolation between PG and MySQL.

Verifies over real dual-entry TCP listeners (system libpq + RawPgWire + real MySQL wire):
- Captures full session identity (PID, ports, backend_pid/connection_id, role, encoding,
  search_path, sql_mode, isolation level, initial timezone) and proves `public.t` <-> `D.t`
  mapping with sentinel `E.t` (`[(1, 10)]` / `[(1, 90)]`).
- Seeds a dedicated MySQL TIMESTAMP probe table `D.tz_probe (id INT PRIMARY KEY, ts TIMESTAMP)`
  under UTC (`+00:00`) with `(1, '2026-01-01 00:00:00')` (Unix epoch `1767225600`).
- Freezes valid UTC + fixed-offset settings per dialect calibrated against real PG / MySQL
  references, while retaining the region-name contrast (`Asia/Shanghai`):
  * PG:
    - `'UTC'` -> display `'2026-01-01 00:00:00+00'`, binary instant `0002ea2f52ba0000`
    - `'Etc/GMT-8'` (IANA fixed-offset UTC+8, POSIX sign `-8` = East of UTC)
      -> display `'2026-01-01 08:00:00+08'`, identical binary instant `0002ea2f52ba0000`
    - `'Etc/GMT+8'` (IANA fixed-offset UTC-8, POSIX sign `+8` = West of UTC, sign-direction proof)
      -> display `'2025-12-31 16:00:00-08'`, identical binary instant `0002ea2f52ba0000`
    - `'Asia/Shanghai'` (retained region-name contrast)
      -> display `'2026-01-01 08:00:00+08'`, identical binary instant `0002ea2f52ba0000`
  * MySQL:
    - `'+00:00'` -> `COM_QUERY` & `COM_STMT_EXECUTE` `'2026-01-01 00:00:00'`
    - `'+08:00'` -> `COM_QUERY` & `COM_STMT_EXECUTE` `'2026-01-01 08:00:00'`
- Executes both `A -> M -> A` and `M -> A -> M` alternations, changing only ONE side at a
  time and immediately reading BOTH sides' `SHOW` / `ParameterStatus` / `@@time_zone` AND
  timezone-sensitive value probes (PG Simple, Extended Params text+binary, Extended Prepared
  text+binary; MySQL COM_QUERY and COM_STMT_PREPARE/EXECUTE).
- Verifies invalid settings (`Mars/Phobos`) return dialect-native errors (`22023` on PG,
  `1298`/`HY000` on MySQL) with zero pseudo-success frames, retain prior settings, leave the
  peer completely unaffected, recover via valid queries on both entries, restore initial
  session settings, and clean up `D.tz_probe` verified via fresh independent connections.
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
    MYSQL_TYPE_TIMESTAMP,
    OID_INT4,
    OID_TIMESTAMPTZ,
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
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

CAPABILITY = "SESSION-IDENTITY.timezone_isolation"

# Instant: 2026-01-01 00:00:00+00
# Unix epoch seconds = 1767225600; PG epoch (2000-01-01 00:00:00+00) = 946684800
# Delta = 820454400 seconds = 820454400_000_000 microseconds
TARGET_UNIX_EPOCH_STR = "1767225600"
TARGET_PG_MICROS = (1767225600 - 946684800) * 1_000_000
TARGET_PG_BINARY_BYTES = struct.pack("!q", TARGET_PG_MICROS)
TARGET_PG_BINARY_HEX = TARGET_PG_BINARY_BYTES.hex()

PG_TZ_UTC = ("UTC", "2026-01-01 00:00:00+00")
PG_TZ_FIXED_EAST8 = ("Etc/GMT-8", "2026-01-01 08:00:00+08")
PG_TZ_FIXED_WEST8 = ("Etc/GMT+8", "2025-12-31 16:00:00-08")
PG_TZ_SHANGHAI = ("Asia/Shanghai", "2026-01-01 08:00:00+08")

MY_TZ_UTC = ("+00:00", "2026-01-01 00:00:00")
MY_TZ_PLUS8 = ("+08:00", "2026-01-01 08:00:00")

PG_TZ_SQL = "SELECT CAST('2026-01-01 00:00:00+00' AS timestamptz) AS ts"
PG_TZ_PARAM_SQL = "SELECT $1::timestamptz AS ts"
PG_TZ_INPUT = "2026-01-01 00:00:00+00"


def _assert_pg_timestamptz_field(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_format: int,
    stage: str,
) -> dict[str, Any]:
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{stage}: expected PGRES_TUPLES_OK: {obs}")
    h.check(len(obs["fields"]) == 1, f"{stage}: expected 1 PG field: {obs['fields']}")
    meta = pg_field_meta(obs)[0]
    h.check(meta["name"] == "ts", f"{stage}: PG field name mismatch: {meta}")
    h.check(meta["oid"] == OID_TIMESTAMPTZ, f"{stage}: PG field oid mismatch: {meta}")
    h.check(meta["size"] == 8, f"{stage}: PG field size mismatch: {meta}")
    h.check(meta["mod"] == -1, f"{stage}: PG field typmod mismatch: {meta}")
    h.check(meta["format"] == expected_format, f"{stage}: PG field format mismatch: {meta}")
    h.check(meta["table"] == 0, f"{stage}: PG expression table OID must be 0: {meta}")
    h.check(meta["attribute"] == 0, f"{stage}: PG expression attr num must be 0: {meta}")
    return meta


def _assert_mysql_ts_col(
    h: CoexistHarness,
    res: dict[str, Any],
    expected_schema: str,
    stage: str,
) -> dict[str, Any]:
    h.check(bool(res["ok"]), f"{stage}: MySQL query failed: {res}")
    h.check(res["warnings"] == 0, f"{stage}: unexpected MySQL warnings: {res}")
    h.check(len(res["columns"]) == 1, f"{stage}: expected 1 MySQL column: {res['columns']}")
    meta = mysql_col_meta(res)[0]
    h.check(meta["catalog"] == "def", f"{stage}: MySQL catalog mismatch: {meta}")
    h.check(meta["schema"] == expected_schema, f"{stage}: MySQL schema mismatch: {meta}")
    h.check(meta["table"] == "tz_probe", f"{stage}: MySQL table mismatch: {meta}")
    h.check(meta["org_table"] == "tz_probe", f"{stage}: MySQL org_table mismatch: {meta}")
    h.check(meta["name"] == "ts", f"{stage}: MySQL col name mismatch: {meta}")
    h.check(meta["org_name"] == "ts", f"{stage}: MySQL org_name mismatch: {meta}")
    h.check(
        meta["type_code"] == MYSQL_TYPE_TIMESTAMP,
        f"{stage}: MySQL col type_code must be TIMESTAMP(7): {meta}",
    )
    h.check(meta["charset"] == 63, f"{stage}: MySQL TIMESTAMP charset must be 63: {meta}")
    h.check(meta["decimals"] == 0, f"{stage}: MySQL TIMESTAMP decimals must be 0: {meta}")
    h.check(meta["length"] > 0, f"{stage}: MySQL TIMESTAMP length must be positive: {meta}")
    return meta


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
    h.check(bool(obs["errors"].get("M")), f"{stage}: PG error message must be non-empty: {obs}")
    h.check(obs["rows"] == [], f"{stage}: pseudo-success rows present on PG error: {obs}")
    h.check(obs["fields"] == [], f"{stage}: pseudo-success fields present on PG error: {obs}")
    h.check(obs["command"] == "", f"{stage}: pseudo-success command tag on PG error: {obs}")
    return {
        "stage": stage,
        "sqlstate": obs["errors"].get("C", ""),
        "severity": obs["errors"].get("S", ""),
        "message": obs["errors"].get("M", ""),
        "errors": dict(obs["errors"]),
    }


def _assert_mysql_error_clean(
    h: CoexistHarness,
    res: dict[str, Any],
    expected_code: int,
    expected_sqlstate: str,
    stage: str,
) -> dict[str, Any]:
    h.check(not res["ok"], f"{stage}: expected MySQL error: {res}")
    h.check(
        res["error_code"] == expected_code,
        f"{stage}: expected MySQL error_code={expected_code}: {res}",
    )
    h.check(
        res["sqlstate"] == expected_sqlstate,
        f"{stage}: expected MySQL sqlstate={expected_sqlstate}: {res}",
    )
    h.check(bool(res["message"]), f"{stage}: MySQL error message must be non-empty: {res}")
    h.check(res["columns"] == [], f"{stage}: pseudo-success columns on MySQL error: {res}")
    h.check(res["rows"] == [], f"{stage}: pseudo-success rows on MySQL error: {res}")
    return {
        "stage": stage,
        "error_code": res["error_code"],
        "sqlstate": res["sqlstate"],
        "message": res["message"],
        "status_flags": res["status_flags"],
        "warnings": res["warnings"],
    }


def _setup_tz_probe_table(h: CoexistHarness, my_m: MysqlWireClient, db_name: str) -> None:
    h.mysql_ok(my_m, "SET time_zone = '+00:00'")
    h.mysql_ok(my_m, f"DROP TABLE IF EXISTS `{db_name}`.`tz_probe`")
    h.mysql_ok(
        my_m,
        f"CREATE TABLE `{db_name}`.`tz_probe` (id INT PRIMARY KEY, ts TIMESTAMP)",
    )
    ins = h.mysql_ok(
        my_m,
        f"INSERT INTO `{db_name}`.`tz_probe` (id, ts) VALUES (1, '2026-01-01 00:00:00')",
    )
    h.check(ins["affected_rows"] == 1 and ins["warnings"] == 0, f"seed tz_probe: {ins}")


def _verify_mapping_and_identity(
    h: CoexistHarness, pg_a: Any, my_m: MysqlWireClient, mode_name: str
) -> dict[str, Any]:
    pg_ctx = h.capture_pg_session_context(pg_a)
    my_ctx = h.capture_mysql_session_context(my_m)

    h.check(pg_ctx["db"] == h.db_d, f"PG db mismatch: {pg_ctx}")
    h.check(pg_ctx["current_database"] == h.db_d, f"PG current_database mismatch: {pg_ctx}")
    h.check(pg_ctx["current_schema"] == "public", f"PG current_schema mismatch: {pg_ctx}")
    h.check(pg_ctx["protocol_version"] >= 3, f"PG protocol_version: {pg_ctx}")
    h.check(pg_ctx["tx_status"] == "I", f"PG initial tx_status: {pg_ctx}")
    h.check(pg_ctx["transaction_isolation"] == "read committed", f"PG iso: {pg_ctx}")
    h.check(my_ctx["transaction_isolation"] == "READ-COMMITTED", f"MySQL iso: {my_ctx}")
    h.check(my_ctx["autocommit"] == "1", f"MySQL autocommit: {my_ctx}")

    pg_init_ordered = h.pg_read_ordered_rows(pg_a, "public.t")
    h.check(pg_init_ordered["rows_text"] == [["1", "10"]], f"PG init ordered: {pg_init_ordered}")
    h.check(
        [f["oid"] for f in pg_init_ordered["fields"]] == [OID_INT4, OID_INT4],
        f"PG init field OIDs: {pg_init_ordered}",
    )

    my_cat = h.mysql_ok(
        my_m,
        "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
        f"WHERE TABLE_SCHEMA IN ('{h.db_d}', '{h.db_e}') AND TABLE_NAME IN ('t', 'tz_probe') "
        "ORDER BY TABLE_SCHEMA, TABLE_NAME",
    )
    expected_cat = sorted([[h.db_d, "t"], [h.db_d, "tz_probe"], [h.db_e, "t"]])
    h.check(my_cat["rows"] == expected_cat, f"MySQL catalog mapping mismatch: {my_cat}")

    my_d_ordered = h.mysql_read_ordered_rows(my_m, h.db_d, "t")
    my_e_ordered = h.mysql_read_ordered_rows(my_m, h.db_e, "t")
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


def _probe_pg_only(
    h: CoexistHarness,
    pg_conn: Any,
    pg_expected: tuple[str, str],
    pg_prep_stmt: str,
    stage: str,
) -> dict[str, Any]:
    pg_tz_name, pg_ts_expected = pg_expected

    show_tz = h.pg_exec_ok(pg_conn, "SHOW TimeZone")
    h.check(show_tz["rows_text"] == [[pg_tz_name]], f"{stage}: SHOW TimeZone expected {pg_tz_name}, got {show_tz}")
    h.check(
        len(show_tz["fields"]) == 1 and show_tz["fields"][0]["name"] == "TimeZone",
        f"{stage}: SHOW TimeZone field mismatch: {show_tz}",
    )

    param_status = h.pq.parameter_status(pg_conn, "TimeZone")
    h.check(
        param_status == pg_tz_name,
        f"{stage}: ParameterStatus(TimeZone) expected {pg_tz_name}, got {param_status!r}",
    )
    tx_status = h.pg_tx_status(pg_conn)
    h.check(tx_status == "I", f"{stage}: PG tx_status expected I, got {tx_status!r}")

    # 1. Simple query (text)
    ts_simple = h.pg_exec_ok(pg_conn, PG_TZ_SQL)
    simple_meta = _assert_pg_timestamptz_field(h, ts_simple, 0, f"{stage}.simple")
    h.check(
        ts_simple["rows_text"] == [[pg_ts_expected]],
        f"{stage}: simple timestamptz expected {pg_ts_expected!r}, got {ts_simple}",
    )

    # 2. Extended PQexecParams text -> text
    ts_params_txt = h.pg_exec_params(
        pg_conn,
        PG_TZ_PARAM_SQL,
        param_types=[OID_TIMESTAMPTZ],
        param_values=[PG_TZ_INPUT],
        param_formats=[0],
        result_format=0,
    )
    params_txt_meta = _assert_pg_timestamptz_field(h, ts_params_txt, 0, f"{stage}.params_text")
    h.check(
        ts_params_txt["rows_text"] == [[pg_ts_expected]],
        f"{stage}: params text timestamptz expected {pg_ts_expected!r}, got {ts_params_txt}",
    )

    # 3. Extended PQexecParams binary -> binary (proves underlying UTC instant is invariant)
    ts_params_bin = h.pg_exec_params(
        pg_conn,
        PG_TZ_PARAM_SQL,
        param_types=[OID_TIMESTAMPTZ],
        param_values=[TARGET_PG_BINARY_BYTES],
        param_formats=[1],
        result_format=1,
    )
    params_bin_meta = _assert_pg_timestamptz_field(h, ts_params_bin, 1, f"{stage}.params_binary")
    h.check(
        ts_params_bin["rows"] == [[TARGET_PG_BINARY_HEX]],
        f"{stage}: params binary timestamptz instant mismatch: expected {TARGET_PG_BINARY_HEX}, got {ts_params_bin}",
    )

    # 4. Extended PQexecPrepared text -> text
    ts_prep_txt = h.pg_exec_prepared(
        pg_conn,
        pg_prep_stmt,
        param_values=[PG_TZ_INPUT],
        param_formats=[0],
        result_format=0,
    )
    prep_txt_meta = _assert_pg_timestamptz_field(h, ts_prep_txt, 0, f"{stage}.prepared_text")
    h.check(
        ts_prep_txt["rows_text"] == [[pg_ts_expected]],
        f"{stage}: prepared text timestamptz expected {pg_ts_expected!r}, got {ts_prep_txt}",
    )

    # 5. Extended PQexecPrepared binary -> text (proves binary instant renders in active session TZ)
    ts_prep_bin2txt = h.pg_exec_prepared(
        pg_conn,
        pg_prep_stmt,
        param_values=[TARGET_PG_BINARY_BYTES],
        param_formats=[1],
        result_format=0,
    )
    prep_bin2txt_meta = _assert_pg_timestamptz_field(
        h, ts_prep_bin2txt, 0, f"{stage}.prepared_bin_to_text"
    )
    h.check(
        ts_prep_bin2txt["rows_text"] == [[pg_ts_expected]],
        f"{stage}: prepared bin->text expected {pg_ts_expected!r}, got {ts_prep_bin2txt}",
    )

    # 6. Extended PQexecPrepared text -> binary (proves instant invariant under prepared binary out)
    ts_prep_txt2bin = h.pg_exec_prepared(
        pg_conn,
        pg_prep_stmt,
        param_values=[PG_TZ_INPUT],
        param_formats=[0],
        result_format=1,
    )
    prep_txt2bin_meta = _assert_pg_timestamptz_field(
        h, ts_prep_txt2bin, 1, f"{stage}.prepared_text_to_bin"
    )
    h.check(
        ts_prep_txt2bin["rows"] == [[TARGET_PG_BINARY_HEX]],
        f"{stage}: prepared text->bin instant mismatch: expected {TARGET_PG_BINARY_HEX}, got {ts_prep_txt2bin}",
    )

    return {
        "show_timezone": show_tz["rows_text"][0][0],
        "parameter_status": param_status,
        "tx_status": tx_status,
        "simple_ts": {
            "sql": PG_TZ_SQL,
            "rows_text": ts_simple["rows_text"],
            "raw_hex": ts_simple["rows"][0][0],
            "command": ts_simple["command"],
            "field_meta": simple_meta,
        },
        "params_text_ts": {
            "sql": PG_TZ_PARAM_SQL,
            "param_oid": OID_TIMESTAMPTZ,
            "param_format": 0,
            "result_format": 0,
            "rows_text": ts_params_txt["rows_text"],
            "field_meta": params_txt_meta,
        },
        "params_binary_ts": {
            "sql": PG_TZ_PARAM_SQL,
            "param_oid": OID_TIMESTAMPTZ,
            "param_format": 1,
            "result_format": 1,
            "raw_hex": ts_params_bin["rows"][0][0],
            "instant_micros": TARGET_PG_MICROS,
            "field_meta": params_bin_meta,
        },
        "prepared_text_ts": {
            "stmt": pg_prep_stmt,
            "rows_text": ts_prep_txt["rows_text"],
            "field_meta": prep_txt_meta,
        },
        "prepared_bin_to_text_ts": {
            "stmt": pg_prep_stmt,
            "rows_text": ts_prep_bin2txt["rows_text"],
            "field_meta": prep_bin2txt_meta,
        },
        "prepared_text_to_bin_ts": {
            "stmt": pg_prep_stmt,
            "raw_hex": ts_prep_txt2bin["rows"][0][0],
            "field_meta": prep_txt2bin_meta,
        },
    }


def _normalize_mysql_binary_ts(raw: str | None, type_code: int) -> str | None:
    """MySQL 8.0 binary protocol encodes TIMESTAMP/DATETIME with 00:00:00 as 4 bytes (YYYY-MM-DD)."""
    if raw is not None and type_code == MYSQL_TYPE_TIMESTAMP and len(raw) == 10 and raw[4] == "-" and raw[7] == "-":
        return f"{raw} 00:00:00"
    return raw


def _probe_mysql_only(
    h: CoexistHarness,
    my_conn: MysqlWireClient,
    db_name: str,
    my_expected: tuple[str, str],
    stage: str,
    *,
    allow_midnight_4byte_binary: bool = False,
) -> dict[str, Any]:
    my_tz_name, my_ts_expected = my_expected

    my_show = h.mysql_ok(my_conn, "SHOW VARIABLES LIKE 'time_zone'")
    h.check(
        my_show["rows"] == [["time_zone", my_tz_name]],
        f"{stage}: MySQL SHOW VARIABLES expected {my_tz_name!r}, got {my_show}",
    )

    my_var = h.mysql_ok(my_conn, "SELECT @@time_zone")
    h.check(
        my_var["rows"] == [[my_tz_name]],
        f"{stage}: MySQL @@time_zone expected {my_tz_name!r}, got {my_var}",
    )

    plain_sql = f"SELECT ts FROM `{db_name}`.`tz_probe` WHERE id = 1"
    my_ts_plain = h.mysql_ok(my_conn, plain_sql)
    plain_meta = _assert_mysql_ts_col(h, my_ts_plain, db_name, f"{stage}.mysql_plain")
    h.check(
        my_ts_plain["rows"] == [[my_ts_expected]],
        f"{stage}: MySQL plain ts expected {my_ts_expected!r}, got {my_ts_plain}",
    )

    prep_sql = f"SELECT ts FROM `{db_name}`.`tz_probe` WHERE id = ?"
    prep = my_conn.stmt_prepare(prep_sql)
    h.check(
        bool(prep["ok"]) and prep["num_params"] == 1 and prep["num_columns"] == 1,
        f"{stage}: MySQL stmt_prepare failed: {prep}",
    )
    stmt_id = prep["stmt_id"]
    try:
        my_ts_prep = my_conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
        prep_meta = _assert_mysql_ts_col(h, my_ts_prep, db_name, f"{stage}.mysql_prepared")
        raw_prep_rows = my_ts_prep["rows"]
        if allow_midnight_4byte_binary and len(raw_prep_rows) == 1 and len(raw_prep_rows[0]) == 1:
            norm_prep_rows = [[_normalize_mysql_binary_ts(raw_prep_rows[0][0], prep_meta["type_code"])]]
        else:
            norm_prep_rows = raw_prep_rows
        h.check(
            norm_prep_rows == [[my_ts_expected]],
            f"{stage}: MySQL prepared ts expected {my_ts_expected!r}, got raw={raw_prep_rows!r}, full={my_ts_prep}",
        )
        my_prep_obs = {
            "sql": prep_sql,
            "stmt_id": stmt_id,
            "param_types": [MYSQL_TYPE_LONG],
            "param_values": [1],
            "rows": norm_prep_rows,
            "raw_rows": raw_prep_rows,
            "warnings": my_ts_prep["warnings"],
            "status_flags": my_ts_prep["status_flags"],
            "column_meta": prep_meta,
        }
    finally:
        my_conn.stmt_close(stmt_id)

    return {
        "show_variables": my_show["rows"],
        "select_var": my_var["rows"],
        "plain_ts": {
            "sql": plain_sql,
            "rows": my_ts_plain["rows"],
            "warnings": my_ts_plain["warnings"],
            "status_flags": my_ts_plain["status_flags"],
            "column_meta": plain_meta,
        },
        "prepared_ts": my_prep_obs,
    }


def _probe_both(
    h: CoexistHarness,
    pg_a: Any,
    my_m: MysqlWireClient,
    pg_expected: tuple[str, str],
    my_expected: tuple[str, str],
    pg_prep_stmt: str,
    stage: str,
) -> dict[str, Any]:
    return {
        "pg": _probe_pg_only(h, pg_a, pg_expected, pg_prep_stmt, stage),
        "mysql": _probe_mysql_only(h, my_m, h.db_d, my_expected, stage),
    }


def _collect_wire_describe_evidence(h: CoexistHarness) -> None:
    """Capture RawPgWire ParameterDescription and RowDescription for timestamptz across v3.0 & v3.2."""
    for proto_ver, label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
        wire = h.open_pg_wire(dbname=h.db_d, version=proto_ver)
        try:
            wire.send_msg(
                b"P",
                build_parse("w_tz_param", PG_TZ_PARAM_SQL, [OID_TIMESTAMPTZ]),
            )
            wire.send_msg(b"D", build_describe("S", "w_tz_param"))
            wire.send_msg(b"C", build_close("S", "w_tz_param"))
            wire.send_msg(b"S", b"")
            msgs = wire.read_until_ready()
            h.check(bool(msgs) and msgs[-1] == (b"Z", b"I"), f"wire describe Z ({label}): {msgs}")
            h.check(not any(tag == b"E" for tag, _ in msgs), f"wire describe error ({label}): {msgs}")

            param_descs = [parse_param_desc(body) for tag, body in msgs if tag == b"t"]
            row_descs = [parse_row_desc(body) for tag, body in msgs if tag == b"T"]
            h.check(param_descs == [[OID_TIMESTAMPTZ]], f"wire param_descs ({label}): {param_descs}")
            h.check(len(row_descs) == 1 and len(row_descs[0]) == 1, f"wire row_descs ({label}): {row_descs}")
            field = row_descs[0][0]
            h.check(field["name"] == "ts", f"wire field name ({label}): {field}")
            h.check(field["oid"] == OID_TIMESTAMPTZ, f"wire field oid ({label}): {field}")
            h.check(field["size"] == 8, f"wire field size ({label}): {field}")
            h.check(field["mod"] == -1, f"wire field mod ({label}): {field}")
            h.check(field["table"] == 0 and field["attribute"] == 0, f"wire field src ({label}): {field}")

            h.record_case(
                f"t8_wire_describe_{label}",
                {
                    "protocol": label,
                    "param_oids": param_descs[0],
                    "row_desc": row_descs[0],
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
    """Replay UTC, fixed offsets (`Etc/GMT-8`, `Etc/GMT+8`), region contrast (`Asia/Shanghai`),
    invalid `Mars/Phobos` (`22023`), and dual-connection isolation on real PG reference."""
    pg_ref_a = h.open_pg_reference()
    if pg_ref_a is None:
        return None, False
    pg_ref_b = h.open_pg_reference_extra()
    h.check(pg_ref_b is not None, "PG reference second connection failed")

    prep_stmt = f"t8_ref_pg_tz_{h.server_pid}_{h.pg_port}"
    orig_tz_b = ""
    try:
        orig_tz_b = h.pg_exec_ok(pg_ref_b, "SHOW TimeZone")["rows_text"][0][0]
        h.pg_exec_ok(pg_ref_b, "SET TIME ZONE 'UTC'")
        h.check(
            h.pg_exec_ok(pg_ref_b, "SHOW TimeZone")["rows_text"] == [["UTC"]],
            "PG ref B initial UTC",
        )

        prep = h.pg_prepare(pg_ref_a, prep_stmt, PG_TZ_PARAM_SQL, param_types=[OID_TIMESTAMPTZ])
        h.check(prep["status"] == PGRES_COMMAND_OK, f"PG ref prepare: {prep}")
        desc = h.pg_describe_prepared(pg_ref_a, prep_stmt)
        h.check(desc["status"] == PGRES_COMMAND_OK and len(desc["fields"]) == 1, f"PG ref desc: {desc}")
        ref_desc_field = pg_field_meta(desc)[0]
        h.check(
            ref_desc_field["name"] == "ts"
            and ref_desc_field["oid"] == OID_TIMESTAMPTZ
            and ref_desc_field["size"] == 8
            and ref_desc_field["mod"] == -1,
            f"PG ref desc field: {ref_desc_field}",
        )

        settings_obs: dict[str, Any] = {}
        for spec in (PG_TZ_UTC, PG_TZ_FIXED_EAST8, PG_TZ_FIXED_WEST8, PG_TZ_SHANGHAI):
            tz_name = spec[0]
            h.pg_exec_ok(pg_ref_a, f"SET TIME ZONE '{tz_name}'")
            obs_a = _probe_pg_only(h, pg_ref_a, spec, prep_stmt, f"pg_ref_{tz_name}")
            # Confirm peer connection B remains unaffected at UTC.
            b_show = h.pg_exec_ok(pg_ref_b, "SHOW TimeZone")
            b_ts = h.pg_exec_ok(pg_ref_b, PG_TZ_SQL)
            h.check(
                b_show["rows_text"] == [["UTC"]] and b_ts["rows_text"] == [[PG_TZ_UTC[1]]],
                f"PG ref peer B isolation violated during {tz_name}: show={b_show}, ts={b_ts}",
            )
            settings_obs[tz_name] = obs_a

        # Observational check on PG POSIX +/-HH:MM sign convention for reference documentation
        posix_probe: dict[str, Any] = {}
        for raw_off, expected_disp in (
            ("-08:00", "2026-01-01 08:00:00+08"),
            ("+08:00", "2025-12-31 16:00:00-08"),
        ):
            h.pg_exec_ok(pg_ref_a, f"SET TIME ZONE '{raw_off}'")
            r_show = h.pg_exec_ok(pg_ref_a, "SHOW TimeZone")["rows_text"][0][0]
            r_ts = h.pg_exec_ok(pg_ref_a, PG_TZ_SQL)["rows_text"][0][0]
            h.check(
                r_show == raw_off and r_ts == expected_disp,
                f"PG ref POSIX sign check {raw_off}: show={r_show}, ts={r_ts}",
            )
            posix_probe[raw_off] = {"show": r_show, "ts": r_ts}

        # Invalid timezone on PG reference under Etc/GMT-8 must fail with 22023 and retain Etc/GMT-8.
        h.pg_exec_ok(pg_ref_a, f"SET TIME ZONE '{PG_TZ_FIXED_EAST8[0]}'")
        bad = h.pg_exec_err(pg_ref_a, "SET TIME ZONE 'Mars/Phobos'", expected_sqlstate="22023")
        bad_err = _assert_pg_error_clean(h, bad, "22023", "pg_ref_invalid_mars")
        h.check(h.pg_tx_status(pg_ref_a) == "I", f"PG ref invalid tx_status: {h.pg_tx_status(pg_ref_a)}")
        retained = _probe_pg_only(h, pg_ref_a, PG_TZ_FIXED_EAST8, prep_stmt, "pg_ref_after_invalid")

        h.pg_exec_ok(pg_ref_a, "RESET TimeZone")
        exact_pg = h.mark_pg_reference_replayed("t8_pg_reference_replay")
        results = {
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": exact_pg,
            "describe_field": ref_desc_field,
            "settings": settings_obs,
            "posix_offset_sign_reference": posix_probe,
            "invalid_mars": bad_err,
            "retained_after_invalid": retained,
        }
        h.record_stage(
            "t8_reference",
            "pg_dual_conn_replay",
            "pg",
            results,
            capability=CAPABILITY,
        )
        return results, exact_pg
    finally:
        for conn in (pg_ref_a, pg_ref_b):
            if conn is not None:
                try:
                    h.pg_exec_ok(conn, "RESET TimeZone")
                except Exception as err:
                    h.cleanup_errors.append(f"t8_pg_ref_reset: {err}")
        try:
            h.pg_exec_ok(pg_ref_a, f"DEALLOCATE {prep_stmt}")
        except Exception:
            pass
        if orig_tz_b:
            try:
                h.pg_exec_ok(pg_ref_b, "RESET TimeZone")
            except Exception:
                pass
        if pg_ref_b is not None:
            h.close_pg(pg_ref_b)
        h.close_pg(pg_ref_a)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay +00:00, +08:00, TIMESTAMP tz_probe (COM_QUERY + COM_STMT_EXECUTE),
    invalid Mars/Phobos (1298/HY000), and dual-connection isolation on real MySQL 8 reference."""
    my_ref_a = h.open_mysql_reference()
    if my_ref_a is None:
        return None
    my_ref_b = h.open_mysql_reference_extra()
    h.check(my_ref_b is not None, "MySQL reference second connection failed")

    ref_db = f"pg20_ref_t8_{h.server_pid}_{h.mysql_port}"
    created = False
    orig_tz_a = ""
    orig_tz_b = ""
    try:
        orig_tz_a = h.mysql_ok(my_ref_a, "SELECT @@time_zone")["rows"][0][0]
        orig_tz_b = h.mysql_ok(my_ref_b, "SELECT @@time_zone")["rows"][0][0]

        h.mysql_ok(my_ref_a, f"CREATE DATABASE `{ref_db}`")
        created = True
        _setup_tz_probe_table(h, my_ref_a, ref_db)
        h.mysql_ok(my_ref_b, "SET time_zone = '+00:00'")

        settings_obs: dict[str, Any] = {}
        for spec in (MY_TZ_UTC, MY_TZ_PLUS8):
            tz_name = spec[0]
            h.mysql_ok(my_ref_a, f"SET time_zone = '{tz_name}'")
            obs_a = _probe_mysql_only(
                h,
                my_ref_a,
                ref_db,
                spec,
                f"mysql_ref_{tz_name}",
                allow_midnight_4byte_binary=True,
            )
            # Confirm peer connection B remains unaffected at +00:00.
            obs_b = _probe_mysql_only(
                h,
                my_ref_b,
                ref_db,
                MY_TZ_UTC,
                f"mysql_ref_peer_b_{tz_name}",
                allow_midnight_4byte_binary=True,
            )
            settings_obs[tz_name] = {"conn_a": obs_a, "conn_b_isolated": obs_b["select_var"]}

        # Invalid timezone on MySQL reference under +08:00 -> 1298/HY000 and retain +08:00.
        bad_m = h.mysql_err(
            my_ref_a,
            "SET time_zone = 'Mars/Phobos'",
            expected_code=1298,
            expected_sqlstate="HY000",
        )
        bad_err = _assert_mysql_error_clean(h, bad_m, 1298, "HY000", "mysql_ref_invalid_mars")
        retained = _probe_mysql_only(
            h,
            my_ref_a,
            ref_db,
            MY_TZ_PLUS8,
            "mysql_ref_after_invalid",
            allow_midnight_4byte_binary=True,
        )

        h.mark_mysql_reference_replayed("t8_mysql_reference_replay")
        results = {
            "database": ref_db,
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "orig_tz_a": orig_tz_a,
            "orig_tz_b": orig_tz_b,
            "settings": settings_obs,
            "invalid_mars": bad_err,
            "retained_after_invalid": retained,
        }
        h.record_stage(
            "t8_reference",
            "mysql_dual_conn_replay",
            "mysql",
            results,
            capability=CAPABILITY,
        )
        return results
    finally:
        for conn, orig in ((my_ref_a, orig_tz_a), (my_ref_b, orig_tz_b)):
            if conn is not None and orig:
                try:
                    escaped = orig.replace("'", "''")
                    conn.query(f"SET time_zone = '{escaped}'")
                except Exception as err:
                    h.cleanup_errors.append(f"t8_my_ref_reset: {err}")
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
    pg_tz_key: str,
    local_pg_probe: dict[str, Any],
    my_tz_key: str,
    local_my_probe: dict[str, Any],
    local_pg_invalid_sqlstate: str | None = None,
    local_my_invalid: dict[str, Any] | None = None,
) -> dict[str, Any]:
    diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
    if pg_ref is not None and pg_tz_key in pg_ref["settings"]:
        ref_pg = pg_ref["settings"][pg_tz_key]
        h.check(
            local_pg_probe["show_timezone"] == ref_pg["show_timezone"],
            f"PG ref SHOW mismatch ({label}/{pg_tz_key}): local={local_pg_probe['show_timezone']} ref={ref_pg['show_timezone']}",
        )
        h.check(
            local_pg_probe["parameter_status"] == ref_pg["parameter_status"],
            f"PG ref ParameterStatus mismatch ({label}/{pg_tz_key})",
        )
        h.check(
            local_pg_probe["simple_ts"]["rows_text"] == ref_pg["simple_ts"]["rows_text"],
            f"PG ref simple value mismatch ({label}/{pg_tz_key})",
        )
        h.check(
            local_pg_probe["params_binary_ts"]["raw_hex"] == ref_pg["params_binary_ts"]["raw_hex"],
            f"PG ref binary instant mismatch ({label}/{pg_tz_key})",
        )
        h.check(
            local_pg_probe["prepared_text_ts"]["rows_text"] == ref_pg["prepared_text_ts"]["rows_text"],
            f"PG ref prepared text mismatch ({label}/{pg_tz_key})",
        )
        loc_f = local_pg_probe["simple_ts"]["field_meta"]
        ref_f = ref_pg["simple_ts"]["field_meta"]
        for k in ("name", "oid", "size", "mod", "format", "table", "attribute"):
            h.check(
                loc_f[k] == ref_f[k],
                f"PG ref field '{k}' mismatch ({label}/{pg_tz_key}): local={loc_f} ref={ref_f}",
            )
        if local_pg_invalid_sqlstate is not None:
            h.check(
                local_pg_invalid_sqlstate == pg_ref["invalid_mars"]["sqlstate"],
                f"PG ref invalid SQLSTATE mismatch ({label}): local={local_pg_invalid_sqlstate} ref={pg_ref['invalid_mars']}",
            )
        diff["pg"] = {
            "compared": True,
            "tz_key": pg_tz_key,
            "server_version_num": pg_ref["server_version_num"],
            "exact_target_180006": pg_ref["exact_target_180006"],
            "exact_field_match": loc_f == ref_f,
            "binary_instant_match": True,
            "metadata_deltas": {
                k: {"local": loc_f[k], "ref": ref_f[k]}
                for k in ("name", "oid", "size", "mod", "format", "table", "attribute")
                if loc_f[k] != ref_f[k]
            },
        }
    if my_ref is not None and my_tz_key in my_ref["settings"]:
        ref_my = my_ref["settings"][my_tz_key]["conn_a"]
        h.check(
            local_my_probe["show_variables"] == ref_my["show_variables"],
            f"MySQL ref SHOW VARIABLES mismatch ({label}/{my_tz_key})",
        )
        h.check(
            local_my_probe["select_var"] == ref_my["select_var"],
            f"MySQL ref @@time_zone mismatch ({label}/{my_tz_key})",
        )
        h.check(
            local_my_probe["plain_ts"]["rows"] == ref_my["plain_ts"]["rows"],
            f"MySQL ref plain ts mismatch ({label}/{my_tz_key})",
        )
        h.check(
            local_my_probe["prepared_ts"]["rows"] == ref_my["prepared_ts"]["rows"],
            f"MySQL ref prepared ts mismatch ({label}/{my_tz_key})",
        )
        col_deltas: dict[str, Any] = {}
        for proto_lbl in ("plain_ts", "prepared_ts"):
            loc_c = local_my_probe[proto_lbl]["column_meta"]
            ref_c = ref_my[proto_lbl]["column_meta"]
            for k in ("catalog", "table", "org_table", "name", "org_name", "type_code", "charset", "decimals"):
                h.check(
                    loc_c[k] == ref_c[k],
                    f"MySQL ref {proto_lbl} col '{k}' mismatch ({label}): local={loc_c} ref={ref_c}",
                )
            col_deltas[proto_lbl] = {
                k: {"local": loc_c[k], "ref": ref_c[k]}
                for k in ("length", "flags")
                if loc_c[k] != ref_c[k]
            }
        if local_my_invalid is not None:
            h.check(
                local_my_invalid["error_code"] == my_ref["invalid_mars"]["error_code"]
                and local_my_invalid["sqlstate"] == my_ref["invalid_mars"]["sqlstate"],
                f"MySQL ref invalid error mismatch ({label}): local={local_my_invalid} ref={my_ref['invalid_mars']}",
            )
        diff["mysql"] = {
            "compared": True,
            "tz_key": my_tz_key,
            "version": my_ref["version"],
            "core_match": True,
            "metadata_deltas": col_deltas,
        }
    return diff


def _verify_independent_cleanup(
    h: CoexistHarness, expected_d: int, expected_e: int
) -> dict[str, Any]:
    """Open fresh independent PG and MySQL connections after dropping tz_probe to verify
    zero residue, table absence, and intact business/sentinel rows."""
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql()
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        pg_tz = h.pg_exec_ok(pg_obs, "SHOW TimeZone")["rows_text"][0][0]
        h.check(pg_tz == "UTC", f"fresh PG connection TimeZone expected UTC, got {pg_tz!r}")
        pg_rows = h.pg_read_ordered_rows(pg_obs, "public.t")
        h.check(
            pg_rows["rows_text"] == [["1", str(expected_d)]],
            f"independent PG public.t mismatch: {pg_rows}",
        )
        h.check(h.pg_tx_status(pg_obs) == "I", f"independent PG tx_status: {h.pg_tx_status(pg_obs)}")

        tz_tbl_check = h.mysql_ok(
            my_obs,
            "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
            f"WHERE TABLE_SCHEMA = '{h.db_d}' AND TABLE_NAME = 'tz_probe'",
        )
        h.check(
            tz_tbl_check["rows"] == [],
            f"D.tz_probe was not dropped cleanly: {tz_tbl_check}",
        )

        my_d_rows = h.mysql_read_ordered_rows(my_obs, h.db_d, "t")
        my_e_rows = h.mysql_read_ordered_rows(my_obs, h.db_e, "t")
        h.check(
            my_d_rows["rows"] == [["1", str(expected_d)]],
            f"independent MySQL D.t mismatch: {my_d_rows}",
        )
        h.check(
            my_e_rows["rows"] == [["1", str(expected_e)]],
            f"independent MySQL E.t sentinel mismatch: {my_e_rows}",
        )

        prep = my_obs.stmt_prepare(f"SELECT v FROM `{h.db_d}`.`t` WHERE id = ?")
        h.check(bool(prep["ok"]), f"independent MySQL stmt_prepare failed: {prep}")
        try:
            prep_res = my_obs.stmt_execute(prep["stmt_id"], [(MYSQL_TYPE_LONG, 1)])
            h.check(
                bool(prep_res["ok"]) and prep_res["rows"] == [[str(expected_d)]],
                f"independent MySQL prepared read mismatch: {prep_res}",
            )
        finally:
            my_obs.stmt_close(prep["stmt_id"])

        return {
            "pg_backend_pid": h.pq.backend_pid(pg_obs),
            "mysql_connection_id": my_obs.connection_id,
            "fresh_pg_timezone": pg_tz,
            "tz_probe_absent": True,
            "pg_d_ordered": pg_rows,
            "mysql_d_ordered": my_d_rows,
            "mysql_e_ordered": my_e_rows,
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
    pg_stmt = f"t8_tz_{mode_slug}"
    prep = h.pg_prepare(pg_a, pg_stmt, PG_TZ_PARAM_SQL, param_types=[OID_TIMESTAMPTZ])
    h.check(prep["status"] == PGRES_COMMAND_OK, f"pg_prepare {pg_stmt}: {prep}")
    desc = h.pg_describe_prepared(pg_a, pg_stmt)
    h.check(desc["status"] == PGRES_COMMAND_OK and len(desc["fields"]) == 1, f"pg_describe {pg_stmt}: {desc}")
    desc_field = pg_field_meta(desc)[0]
    h.check(
        desc_field["name"] == "ts"
        and desc_field["oid"] == OID_TIMESTAMPTZ
        and desc_field["size"] == 8
        and desc_field["mod"] == -1,
        f"pg_describe field {pg_stmt}: {desc_field}",
    )

    identity = _verify_mapping_and_identity(h, pg_a, my_m, mode_name)
    orig_my_tz = identity["mysql_session"]["time_zone"]
    business_ids: list[str] = []

    try:
        # =====================================================================
        # 1. Fixed offset A -> M -> A (PG Etc/GMT-8 [+08] & Etc/GMT+8 [-08] vs MySQL +08:00)
        # =====================================================================
        cid_ama = f"t8_fixed_offset_a_m_a_{mode_name}"
        h.record_stage(cid_ama, "init_and_mapping", "dual", identity, capability=CAPABILITY)

        h.pg_exec_ok(pg_a, "SET TIME ZONE 'UTC'")
        h.mysql_ok(my_m, "SET time_zone = '+00:00'")
        ama_0 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_UTC, pg_stmt, f"{cid_ama}.baseline_utc")
        h.record_stage(cid_ama, "baseline_utc", "dual", ama_0, capability=CAPABILITY)

        h.pg_exec_ok(pg_a, f"SET TIME ZONE '{PG_TZ_FIXED_EAST8[0]}'")
        ama_1 = _probe_both(h, pg_a, my_m, PG_TZ_FIXED_EAST8, MY_TZ_UTC, pg_stmt, f"{cid_ama}.after_pg_fixed_east8")
        h.record_stage(cid_ama, "after_pg_fixed_east8", "dual", ama_1, capability=CAPABILITY)

        h.mysql_ok(my_m, "SET time_zone = '+08:00'")
        ama_2 = _probe_both(h, pg_a, my_m, PG_TZ_FIXED_EAST8, MY_TZ_PLUS8, pg_stmt, f"{cid_ama}.after_mysql_plus8")
        h.record_stage(cid_ama, "after_mysql_plus8", "dual", ama_2, capability=CAPABILITY)

        h.pg_exec_ok(pg_a, "SET TIME ZONE 'UTC'")
        ama_3 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_PLUS8, pg_stmt, f"{cid_ama}.after_pg_utc")
        h.record_stage(cid_ama, "after_pg_utc", "dual", ama_3, capability=CAPABILITY)

        h.mysql_ok(my_m, "SET time_zone = '+00:00'")
        ama_4 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_UTC, pg_stmt, f"{cid_ama}.after_mysql_utc")
        h.record_stage(cid_ama, "after_mysql_utc", "dual", ama_4, capability=CAPABILITY)

        # POSIX sign-direction proof: Etc/GMT+8 is UTC-8 (16:00:00-08), MySQL stays +00:00
        h.pg_exec_ok(pg_a, f"SET TIME ZONE '{PG_TZ_FIXED_WEST8[0]}'")
        ama_5 = _probe_both(h, pg_a, my_m, PG_TZ_FIXED_WEST8, MY_TZ_UTC, pg_stmt, f"{cid_ama}.after_pg_fixed_west8")
        h.record_stage(cid_ama, "after_pg_fixed_west8_sign_proof", "dual", ama_5, capability=CAPABILITY)

        h.pg_exec_ok(pg_a, "SET TIME ZONE 'UTC'")
        ama_6 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_UTC, pg_stmt, f"{cid_ama}.restore_utc")

        diff_ama_east = _compare_with_references(
            h,
            f"{cid_ama}_east8",
            pg_ref,
            my_ref,
            pg_tz_key=PG_TZ_FIXED_EAST8[0],
            local_pg_probe=ama_2["pg"],
            my_tz_key=MY_TZ_PLUS8[0],
            local_my_probe=ama_2["mysql"],
        )
        diff_ama_west = _compare_with_references(
            h,
            f"{cid_ama}_west8",
            pg_ref,
            my_ref,
            pg_tz_key=PG_TZ_FIXED_WEST8[0],
            local_pg_probe=ama_5["pg"],
            my_tz_key=MY_TZ_UTC[0],
            local_my_probe=ama_5["mysql"],
        )

        h.record_case(
            cid_ama,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "describe_field": desc_field,
                "baseline_utc": ama_0,
                "after_pg_fixed_east8": ama_1,
                "after_mysql_plus8": ama_2,
                "after_pg_utc": ama_3,
                "after_mysql_utc": ama_4,
                "after_pg_fixed_west8": ama_5,
                "restore_utc": ama_6,
                "reference_diff_east8": diff_ama_east,
                "reference_diff_west8": diff_ama_west,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        business_ids.append(cid_ama)

        # =====================================================================
        # 2. Fixed offset reverse order M -> A -> M
        # =====================================================================
        cid_mam = f"t8_fixed_offset_m_a_m_{mode_name}"
        h.mysql_ok(my_m, "SET time_zone = '+08:00'")
        mam_1 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_PLUS8, pg_stmt, f"{cid_mam}.after_mysql_plus8")
        h.record_stage(cid_mam, "after_mysql_plus8", "dual", mam_1, capability=CAPABILITY)

        h.pg_exec_ok(pg_a, f"SET TIME ZONE '{PG_TZ_FIXED_EAST8[0]}'")
        mam_2 = _probe_both(h, pg_a, my_m, PG_TZ_FIXED_EAST8, MY_TZ_PLUS8, pg_stmt, f"{cid_mam}.after_pg_fixed_east8")
        h.record_stage(cid_mam, "after_pg_fixed_east8", "dual", mam_2, capability=CAPABILITY)

        h.mysql_ok(my_m, "SET time_zone = '+00:00'")
        mam_3 = _probe_both(h, pg_a, my_m, PG_TZ_FIXED_EAST8, MY_TZ_UTC, pg_stmt, f"{cid_mam}.after_mysql_utc")
        h.record_stage(cid_mam, "after_mysql_utc", "dual", mam_3, capability=CAPABILITY)

        h.pg_exec_ok(pg_a, "SET TIME ZONE 'UTC'")
        mam_4 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_UTC, pg_stmt, f"{cid_mam}.after_pg_utc")
        h.record_stage(cid_mam, "after_pg_utc", "dual", mam_4, capability=CAPABILITY)

        diff_mam = _compare_with_references(
            h,
            cid_mam,
            pg_ref,
            my_ref,
            pg_tz_key=PG_TZ_UTC[0],
            local_pg_probe=mam_4["pg"],
            my_tz_key=MY_TZ_UTC[0],
            local_my_probe=mam_4["mysql"],
        )

        h.record_case(
            cid_mam,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "after_mysql_plus8": mam_1,
                "after_pg_fixed_east8": mam_2,
                "after_mysql_utc": mam_3,
                "after_pg_utc": mam_4,
                "reference_diff": diff_mam,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        business_ids.append(cid_mam)

        # =====================================================================
        # 3. Retained region-name contrast (`Asia/Shanghai` vs `+08:00`) in both A->M->A & M->A->M
        # =====================================================================
        cid_reg = f"t8_region_contrast_both_orders_{mode_name}"
        h.pg_exec_ok(pg_a, f"SET TIME ZONE '{PG_TZ_SHANGHAI[0]}'")
        reg_am_1 = _probe_both(h, pg_a, my_m, PG_TZ_SHANGHAI, MY_TZ_UTC, pg_stmt, f"{cid_reg}.am_pg_shanghai")
        h.mysql_ok(my_m, "SET time_zone = '+08:00'")
        reg_am_2 = _probe_both(h, pg_a, my_m, PG_TZ_SHANGHAI, MY_TZ_PLUS8, pg_stmt, f"{cid_reg}.am_mysql_plus8")
        h.pg_exec_ok(pg_a, "SET TIME ZONE 'UTC'")
        reg_am_3 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_PLUS8, pg_stmt, f"{cid_reg}.am_pg_utc")
        h.mysql_ok(my_m, "SET time_zone = '+00:00'")
        reg_am_4 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_UTC, pg_stmt, f"{cid_reg}.am_mysql_utc")
        h.record_stage(cid_reg, "region_a_then_m", "dual", {"am_1": reg_am_1, "am_2": reg_am_2, "am_3": reg_am_3, "am_4": reg_am_4}, capability=CAPABILITY)

        h.mysql_ok(my_m, "SET time_zone = '+08:00'")
        reg_ma_1 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_PLUS8, pg_stmt, f"{cid_reg}.ma_mysql_plus8")
        h.pg_exec_ok(pg_a, f"SET TIME ZONE '{PG_TZ_SHANGHAI[0]}'")
        reg_ma_2 = _probe_both(h, pg_a, my_m, PG_TZ_SHANGHAI, MY_TZ_PLUS8, pg_stmt, f"{cid_reg}.ma_pg_shanghai")
        h.mysql_ok(my_m, "SET time_zone = '+00:00'")
        reg_ma_3 = _probe_both(h, pg_a, my_m, PG_TZ_SHANGHAI, MY_TZ_UTC, pg_stmt, f"{cid_reg}.ma_mysql_utc")
        h.pg_exec_ok(pg_a, "SET TIME ZONE 'UTC'")
        reg_ma_4 = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_UTC, pg_stmt, f"{cid_reg}.ma_pg_utc")
        h.record_stage(cid_reg, "region_m_then_a", "dual", {"ma_1": reg_ma_1, "ma_2": reg_ma_2, "ma_3": reg_ma_3, "ma_4": reg_ma_4}, capability=CAPABILITY)

        diff_reg = _compare_with_references(
            h,
            cid_reg,
            pg_ref,
            my_ref,
            pg_tz_key=PG_TZ_SHANGHAI[0],
            local_pg_probe=reg_am_2["pg"],
            my_tz_key=MY_TZ_PLUS8[0],
            local_my_probe=reg_am_2["mysql"],
        )

        h.record_case(
            cid_reg,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "a_then_m": {"am_1": reg_am_1, "am_2": reg_am_2, "am_3": reg_am_3, "am_4": reg_am_4},
                "m_then_a": {"ma_1": reg_ma_1, "ma_2": reg_ma_2, "ma_3": reg_ma_3, "ma_4": reg_ma_4},
                "reference_diff": diff_reg,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        business_ids.append(cid_reg)

        # =====================================================================
        # 4. Invalid timezone (`Mars/Phobos`) on PG & MySQL retains prior values,
        #    recovers cleanly on both entries, and restores initial session values.
        # =====================================================================
        cid_inv = f"t8_invalid_timezone_recovery_{mode_name}"
        h.pg_exec_ok(pg_a, f"SET TIME ZONE '{PG_TZ_FIXED_EAST8[0]}'")
        h.mysql_ok(my_m, "SET time_zone = '+08:00'")

        pg_bad = h.pg_exec_err(pg_a, "SET TIME ZONE 'Mars/Phobos'", expected_sqlstate="22023")
        pg_bad_err = _assert_pg_error_clean(h, pg_bad, "22023", f"{cid_inv}.pg_mars_fixed")
        h.check(h.pg_tx_status(pg_a) == "I", f"{cid_inv}: PG tx_status after 22023")
        after_pg_bad_fixed = _probe_both(
            h, pg_a, my_m, PG_TZ_FIXED_EAST8, MY_TZ_PLUS8, pg_stmt, f"{cid_inv}.after_pg_mars_fixed"
        )
        pg_rec_1 = h.pg_read_ordered_rows(pg_a, "public.t")
        my_rec_1_d = h.mysql_read_ordered_rows(my_m, h.db_d, "t")
        my_rec_1_e = h.mysql_read_ordered_rows(my_m, h.db_e, "t")
        h.check(pg_rec_1["rows_text"] == [["1", "10"]], f"{cid_inv}: PG recovery D.t: {pg_rec_1}")
        h.check(my_rec_1_d["rows"] == [["1", "10"]], f"{cid_inv}: MySQL peer D.t: {my_rec_1_d}")
        h.check(my_rec_1_e["rows"] == [["1", "90"]], f"{cid_inv}: MySQL sentinel E.t: {my_rec_1_e}")
        h.record_stage(
            cid_inv,
            "after_pg_invalid_mars_under_fixed",
            "dual",
            {
                "first_error": pg_bad_err,
                "probes": after_pg_bad_fixed,
                "pg_recovery": pg_rec_1,
                "mysql_d": my_rec_1_d,
                "mysql_e": my_rec_1_e,
            },
            capability=CAPABILITY,
        )

        my_bad = h.mysql_err(
            my_m,
            "SET time_zone = 'Mars/Phobos'",
            expected_code=1298,
            expected_sqlstate="HY000",
        )
        my_bad_err = _assert_mysql_error_clean(h, my_bad, 1298, "HY000", f"{cid_inv}.mysql_mars")
        after_my_bad = _probe_both(
            h, pg_a, my_m, PG_TZ_FIXED_EAST8, MY_TZ_PLUS8, pg_stmt, f"{cid_inv}.after_mysql_mars"
        )
        my_rec_2_d = h.mysql_read_ordered_rows(my_m, h.db_d, "t")
        my_rec_2_e = h.mysql_read_ordered_rows(my_m, h.db_e, "t")
        pg_rec_2 = h.pg_read_ordered_rows(pg_a, "public.t")
        h.check(my_rec_2_d["rows"] == [["1", "10"]], f"{cid_inv}: MySQL recovery D.t: {my_rec_2_d}")
        h.check(my_rec_2_e["rows"] == [["1", "90"]], f"{cid_inv}: MySQL sentinel E.t: {my_rec_2_e}")
        h.check(pg_rec_2["rows_text"] == [["1", "10"]], f"{cid_inv}: PG peer D.t: {pg_rec_2}")
        h.record_stage(
            cid_inv,
            "after_mysql_invalid_mars",
            "dual",
            {
                "first_error": my_bad_err,
                "probes": after_my_bad,
                "mysql_recovery": my_rec_2_d,
                "mysql_e": my_rec_2_e,
                "pg_peer": pg_rec_2,
            },
            capability=CAPABILITY,
        )

        # Also confirm invalid PG timezone under region name retains Asia/Shanghai cleanly.
        h.pg_exec_ok(pg_a, f"SET TIME ZONE '{PG_TZ_SHANGHAI[0]}'")
        pg_bad_reg = h.pg_exec_err(pg_a, "SET TIME ZONE 'Mars/Phobos'", expected_sqlstate="22023")
        pg_bad_reg_err = _assert_pg_error_clean(h, pg_bad_reg, "22023", f"{cid_inv}.pg_mars_region")
        h.check(h.pg_tx_status(pg_a) == "I", f"{cid_inv}: PG tx_status after region 22023")
        after_pg_bad_reg = _probe_both(
            h, pg_a, my_m, PG_TZ_SHANGHAI, MY_TZ_PLUS8, pg_stmt, f"{cid_inv}.after_pg_mars_region"
        )
        pg_rec_3 = h.pg_read_ordered_rows(pg_a, "public.t")
        h.check(pg_rec_3["rows_text"] == [["1", "10"]], f"{cid_inv}: PG region recovery D.t: {pg_rec_3}")

        # Restore both to default UTC / +00:00 and then restore MySQL initial time_zone.
        h.pg_exec_ok(pg_a, "RESET TimeZone")
        h.mysql_ok(my_m, "SET time_zone = '+00:00'")
        after_reset = _probe_both(h, pg_a, my_m, PG_TZ_UTC, MY_TZ_UTC, pg_stmt, f"{cid_inv}.after_reset")

        escaped_orig = orig_my_tz.replace("'", "''")
        h.mysql_ok(my_m, f"SET time_zone = '{escaped_orig}'")
        restored_my_tz = h.mysql_ok(my_m, "SELECT @@time_zone")["rows"][0][0]
        h.check(
            restored_my_tz == orig_my_tz,
            f"{cid_inv}: restore MySQL orig_tz expected {orig_my_tz!r}, got {restored_my_tz!r}",
        )
        h.record_stage(
            cid_inv,
            "restored_to_initial",
            "dual",
            {"after_reset": after_reset, "restored_mysql_orig_tz": restored_my_tz},
            capability=CAPABILITY,
        )

        diff_inv = _compare_with_references(
            h,
            cid_inv,
            pg_ref,
            my_ref,
            pg_tz_key=PG_TZ_FIXED_EAST8[0],
            local_pg_probe=after_pg_bad_fixed["pg"],
            my_tz_key=MY_TZ_PLUS8[0],
            local_my_probe=after_my_bad["mysql"],
            local_pg_invalid_sqlstate=pg_bad_err["sqlstate"],
            local_my_invalid=my_bad_err,
        )

        h.record_case(
            cid_inv,
            {
                "pg_protocol_mode": mode_name,
                "pg_bad_error_fixed": pg_bad_err,
                "after_pg_bad_fixed": after_pg_bad_fixed,
                "mysql_bad_error": my_bad_err,
                "after_mysql_bad": after_my_bad,
                "pg_bad_error_region": pg_bad_reg_err,
                "after_pg_bad_region": after_pg_bad_reg,
                "after_reset": after_reset,
                "restored_mysql_orig_tz": restored_my_tz,
                "reference_diff": diff_inv,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        business_ids.append(cid_inv)
    finally:
        try:
            h.pg_exec_ok(pg_a, "RESET TimeZone")
        except Exception as err:
            h.cleanup_errors.append(f"t8_reset_pg_tz({mode_name}): {err}")
        try:
            escaped_orig = orig_my_tz.replace("'", "''")
            my_m.query(f"SET time_zone = '{escaped_orig}'")
        except Exception as err:
            h.cleanup_errors.append(f"t8_reset_my_tz({mode_name}): {err}")
        try:
            h.pg_exec_ok(pg_a, f"DEALLOCATE {pg_stmt}")
        except Exception as err:
            h.cleanup_errors.append(f"t8_deallocate({mode_name}): {err}")

    return business_ids


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_08_timezone",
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
        orig_outer_tz = ""
        try:
            orig_outer_tz = h.mysql_ok(my_m, "SELECT @@time_zone")["rows"][0][0]
            _setup_tz_probe_table(h, my_m, db_d)
            for mode_name, extra_params in h.protocol_modes():
                pg_a = h.open_pg(dbname=db_d, extra_params=extra_params)
                try:
                    h.configure_rc_isolation(pg_a, my_m)
                    h.reset_business_rows(my_m, d_val=10, e_val=90)
                    business_case_ids.extend(
                        _run_mode_suite(
                            h,
                            mode_name,
                            pg_a,
                            my_m,
                            pg_ref_results,
                            my_ref_results,
                            both_refs_replayed,
                            both_refs_exact,
                        )
                    )
                finally:
                    h.close_pg(pg_a)
        finally:
            try:
                if orig_outer_tz:
                    escaped = orig_outer_tz.replace("'", "''")
                    my_m.query(f"SET time_zone = '{escaped}'")
                else:
                    my_m.query("SET time_zone = '+00:00'")
                drop_res = my_m.query(f"DROP TABLE IF EXISTS `{db_d}`.`tz_probe`")
                if not drop_res["ok"]:
                    h.cleanup_errors.append(f"t8_drop_tz_probe: {drop_res}")
                h.reset_business_rows(my_m, d_val=10, e_val=90)
            except Exception as err:
                h.cleanup_errors.append(f"t8_final_cleanup: {err}")
            h.close_mysql(my_m)

        cleanup_obs = _verify_independent_cleanup(h, expected_d=10, expected_e=90)
        h.record_case(
            "t8_independent_cleanup_verify",
            cleanup_obs,
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
            cleanup_verified=True,
        )
        h.mark_cleanup_verified(business_case_ids)


if __name__ == "__main__":
    main()
