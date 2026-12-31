# Copyright 2026 AsterSQL.
"""Task 9 acceptance script: PG search_path and MySQL sql_mode cross-entry isolation.

Verifies over real dual-entry TCP listeners (system libpq + real MySQL wire):
- PG A toggles `SET search_path TO public` and `SET search_path TO pg_catalog, public`,
  verified via `SHOW search_path`, `SELECT current_setting('search_path')`,
  distinguishing active-schema resolution (`SELECT current_schema()`,
  `SELECT current_schemas(false)`, `SELECT current_schemas(true)`), unqualified user
  table resolution (`SELECT v FROM t WHERE id = 1` across Simple, `PQexecParams`
  text/binary, and `PQprepare`/`PQdescribePrepared`/`PQexecPrepared` text/binary), and
  unqualified catalog resolution (`SELECT oid FROM pg_namespace WHERE nspname = 'public'`
  across Simple & `PQexecParams`).
- MySQL M toggles `SET SESSION sql_mode = ''` and `SET SESSION sql_mode = 'ANSI_QUOTES'`,
  verified via `SELECT @@sql_mode`, `SHOW SESSION VARIABLES LIKE 'sql_mode'`, and
  distinguishing double-quote parser probes:
  * under `''`: `SELECT "abc"` returns literal `'abc'` (`COM_QUERY` + `COM_STMT`).
  * under `'ANSI_QUOTES'`: `SELECT "v" FROM D.t WHERE id = 1` resolves column `v` = `10`
    (`COM_QUERY` + `COM_STMT`), while `SELECT "abc"` fails with MySQL `1054`/`42S22`
    unknown column with no pseudo-success frame.
- Covers `A -> M -> A`, `M -> A -> M`, and dialect-native invalid-value recovery
  (`SET search_path TO` -> PG `42601`; `SET SESSION sql_mode = 'INVALID_COEXIST_MODE'` ->
  MySQL `1231`/`42000`) across PG libpq protocol modes (`default`, `3.0`, `3.2`) plus raw
  wire `Parse`/`Describe` probes (`3.0`, `3.2`).
- Replays full same-dialect semantics on real PG reference (`PG18_REFERENCE_DSN`) and
  real MySQL 8 reference (`MYSQL8_REFERENCE_HOST`/`PORT`) using dedicated objects cleaned
  up and verified absent in `finally`, plus independent post-run cleanup observers.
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
    OID_OID,
    OID_TEXT,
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

CAPABILITY = "SESSION-IDENTITY.dialect_settings_isolation"

_PG_EXPECTED_RESOLUTION: dict[str, dict[str, Any]] = {
    "public": {
        "current_schema": "public",
        "current_schemas_false": ["public"],
        "current_schemas_true": ["pg_catalog", "public"],
    },
    "pg_catalog, public": {
        "current_schema": "pg_catalog",
        "current_schemas_false": ["pg_catalog", "public"],
        "current_schemas_true": ["pg_catalog", "public"],
    },
}


def _parse_pg_name_array(raw: str) -> list[str]:
    """Parse PostgreSQL text `name[]` literal (`{a,b}` or `{\"a\",\"b\"}`) into element names."""
    if len(raw) < 2 or raw[0] != "{" or raw[-1] != "}":
        raise AssertionError(f"invalid PG array literal: {raw!r}")
    inner = raw[1:-1]
    if not inner:
        return []
    out: list[str] = []
    for elem in inner.split(","):
        if len(elem) >= 2 and elem[0] == '"' and elem[-1] == '"':
            out.append(elem[1:-1].replace('\\"', '"'))
        else:
            out.append(elem)
    return out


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


def _assert_pg_text_field(
    h: CoexistHarness, obs: dict[str, Any], expected_name: str
) -> dict[str, Any]:
    h.check(obs["status"] == PGRES_TUPLES_OK, f"expected PGRES_TUPLES_OK: {obs}")
    h.check(len(obs["fields"]) == 1, f"expected 1 PG field: {obs['fields']}")
    field = obs["fields"][0]
    h.check(field["name"] == expected_name, f"PG text field name mismatch: {field}")
    h.check(field["oid"] == OID_TEXT, f"PG text field oid mismatch: {field}")
    h.check(field["format"] == 0, f"PG text field format mismatch: {field}")
    return pg_field_meta(obs)[0]


def _assert_pg_oid_field(
    h: CoexistHarness, obs: dict[str, Any], expected_name: str
) -> dict[str, Any]:
    h.check(obs["status"] == PGRES_TUPLES_OK, f"expected PGRES_TUPLES_OK: {obs}")
    h.check(len(obs["fields"]) == 1, f"expected 1 PG field: {obs['fields']}")
    field = obs["fields"][0]
    h.check(field["name"] == expected_name, f"PG oid field name mismatch: {field}")
    h.check(field["oid"] == OID_OID, f"PG oid field oid mismatch: {field}")
    h.check(field["size"] == 4, f"PG oid field size mismatch: {field}")
    h.check(field["format"] == 0, f"PG oid field format mismatch: {field}")
    return pg_field_meta(obs)[0]


def _assert_mysql_int_col(
    h: CoexistHarness, res: dict[str, Any], expected_name: str
) -> dict[str, Any]:
    h.check(bool(res["ok"]), f"MySQL int query failed: {res}")
    h.check(res["warnings"] == 0, f"unexpected MySQL warnings: {res}")
    h.check(len(res["columns"]) == 1, f"expected 1 MySQL column: {res['columns']}")
    col = res["columns"][0]
    h.check(col["name"] == expected_name, f"MySQL int col name mismatch: {col}")
    h.check(col["type_code"] == MYSQL_TYPE_LONG, f"MySQL int col type_code mismatch: {col}")
    h.check(col["charset"] == 63, f"MySQL int col charset mismatch: {col}")
    h.check(col["decimals"] == 0, f"MySQL int col decimals mismatch: {col}")
    h.check(col["length"] > 0, f"MySQL int col length mismatch: {col}")
    return mysql_col_meta(res)[0]


def _assert_mysql_str_col(
    h: CoexistHarness, res: dict[str, Any], label: str
) -> dict[str, Any]:
    h.check(bool(res["ok"]), f"{label}: MySQL string query failed: {res}")
    h.check(res["warnings"] == 0, f"{label}: unexpected MySQL warnings: {res}")
    h.check(len(res["columns"]) == 1, f"{label}: expected 1 MySQL column: {res['columns']}")
    col = res["columns"][0]
    h.check(col["type_code"] in (0x0F, 0xFD, 0xFE), f"{label}: expected string type_code: {col}")
    h.check(col["length"] >= 0, f"{label}: unexpected column length: {col}")
    return mysql_col_meta(res)[0]


def _assert_pg_error(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_sqlstate: str,
    label: str,
) -> dict[str, Any]:
    h.check(obs["status"] == PGRES_FATAL_ERROR, f"{label}: expected PGRES_FATAL_ERROR: {obs}")
    h.check(
        obs["errors"].get("C") == expected_sqlstate,
        f"{label}: expected SQLSTATE {expected_sqlstate}, got {obs['errors']}",
    )
    h.check(bool(obs["errors"].get("M")), f"{label}: expected non-empty PG error message: {obs}")
    h.check(obs["rows"] == [], f"{label}: expected no rows on PG error: {obs}")
    h.check(obs["fields"] == [], f"{label}: expected no fields on PG error: {obs}")
    return {
        "sqlstate": obs["errors"].get("C", ""),
        "severity": obs["errors"].get("S", ""),
        "message": obs["errors"].get("M", ""),
        "row_count": len(obs["rows"]),
        "field_count": len(obs["fields"]),
    }


def _assert_mysql_error(
    h: CoexistHarness,
    res: dict[str, Any],
    expected_code: int,
    expected_sqlstate: str,
    label: str,
) -> dict[str, Any]:
    h.check(not res["ok"], f"{label}: expected MySQL error, got ok={res}")
    h.check(res["error_code"] == expected_code, f"{label}: expected code {expected_code}: {res}")
    h.check(
        res["sqlstate"] == expected_sqlstate,
        f"{label}: expected SQLSTATE {expected_sqlstate}: {res}",
    )
    h.check(bool(res["message"]), f"{label}: expected non-empty MySQL error message: {res}")
    h.check(res["rows"] == [], f"{label}: expected no rows on MySQL error: {res}")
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


def _probe_pg(
    h: CoexistHarness,
    pg_a: Any,
    expected_path: str,
    val_stmt: str,
    desc_field: dict[str, Any],
    table_name: str = "t",
) -> dict[str, Any]:
    """Probe PG search_path readback, active schema resolution, unqualified user table
    (Simple, PQexecParams text/binary, PQexecPrepared text/binary), and unqualified
    pg_namespace catalog resolution."""
    h.check(h.pg_tx_status(pg_a) == "I", f"PG pre-probe tx_status: {h.pg_tx_status(pg_a)}")
    exp_bin_10 = struct.pack("!i", 10).hex()

    show_sp = h.pg_exec_ok(pg_a, "SHOW search_path")
    show_sp_meta = _assert_pg_text_field(h, show_sp, "search_path")
    h.check(show_sp["rows_text"] == [[expected_path]], f"SHOW search_path: {show_sp}")
    h.check(show_sp["command"] == "SHOW", f"SHOW search_path command: {show_sp}")

    cur_sp = h.pg_exec_ok(pg_a, "SELECT current_setting('search_path')")
    cur_sp_meta = _assert_pg_text_field(h, cur_sp, "current_setting")
    h.check(cur_sp["rows_text"] == [[expected_path]], f"current_setting: {cur_sp}")

    # Distinguishing schema-resolution checks: public vs pg_catalog, public
    expected_res = _PG_EXPECTED_RESOLUTION[expected_path]
    cur_schema_simple = h.pg_exec_ok(pg_a, "SELECT current_schema()")
    h.check(
        cur_schema_simple["rows_text"] == [[expected_res["current_schema"]]],
        f"current_schema() mismatch for {expected_path!r}: {cur_schema_simple}",
    )
    cur_schema_params = h.pg_exec_params(pg_a, "SELECT current_schema()", result_format=0)
    h.check(
        cur_schema_params["status"] == PGRES_TUPLES_OK
        and cur_schema_params["rows_text"] == [[expected_res["current_schema"]]],
        f"current_schema() params mismatch for {expected_path!r}: {cur_schema_params}",
    )

    cur_schemas_simple = h.pg_exec_ok(
        pg_a,
        "SELECT current_schemas(false), current_schemas(true) "
        "FROM pg_namespace WHERE nspname = 'public'",
    )
    h.check(
        len(cur_schemas_simple["rows_text"]) == 1
        and len(cur_schemas_simple["rows_text"][0]) == 2,
        f"current_schemas simple shape mismatch for {expected_path!r}: {cur_schemas_simple}",
    )
    parsed_schemas_false = _parse_pg_name_array(cur_schemas_simple["rows_text"][0][0])
    parsed_schemas_true = _parse_pg_name_array(cur_schemas_simple["rows_text"][0][1])
    h.check(
        parsed_schemas_false == expected_res["current_schemas_false"]
        and parsed_schemas_true == expected_res["current_schemas_true"],
        f"current_schemas simple mismatch for {expected_path!r}: "
        f"false={parsed_schemas_false} true={parsed_schemas_true} raw={cur_schemas_simple}",
    )
    cur_schemas_params = h.pg_exec_params(
        pg_a,
        "SELECT current_schemas(false), current_schemas(true) "
        "FROM pg_namespace WHERE nspname = 'public'",
        result_format=0,
    )
    h.check(
        cur_schemas_params["status"] == PGRES_TUPLES_OK
        and cur_schemas_params["rows_text"] == cur_schemas_simple["rows_text"],
        f"current_schemas params mismatch for {expected_path!r}: {cur_schemas_params}",
    )

    # Unqualified user table resolution via search_path across Simple & Extended (text/binary)
    t_simple = h.pg_exec_ok(pg_a, f"SELECT v FROM {table_name} WHERE id = 1")
    t_simple_meta = _assert_pg_int4_field(h, t_simple, "v", 0)
    h.check(t_simple["rows_text"] == [["10"]], f"unqualified {table_name} simple: {t_simple}")

    t_params_txt = h.pg_exec_params(
        pg_a,
        f"SELECT v FROM {table_name} WHERE id = $1::int4",
        param_types=[OID_INT4],
        param_values=["1"],
        param_formats=[0],
        result_format=0,
    )
    t_params_txt_meta = _assert_pg_int4_field(h, t_params_txt, "v", 0)
    h.check(
        t_params_txt["rows_text"] == [["10"]],
        f"unqualified {table_name} params text: {t_params_txt}",
    )

    t_params_bin = h.pg_exec_params(
        pg_a,
        f"SELECT v FROM {table_name} WHERE id = $1::int4",
        param_types=[OID_INT4],
        param_values=[struct.pack("!i", 1)],
        param_formats=[1],
        result_format=1,
    )
    t_params_bin_meta = _assert_pg_int4_field(h, t_params_bin, "v", 1)
    h.check(
        t_params_bin["rows"] == [[exp_bin_10]],
        f"unqualified {table_name} params binary: {t_params_bin}",
    )

    t_prep_txt = h.pg_exec_prepared(
        pg_a, val_stmt, param_values=["1"], param_formats=[0], result_format=0
    )
    t_prep_txt_meta = _assert_pg_int4_field(h, t_prep_txt, "v", 0)
    h.check(t_prep_txt["rows_text"] == [["10"]], f"prepared text {val_stmt}: {t_prep_txt}")

    t_prep_bin = h.pg_exec_prepared(
        pg_a, val_stmt, param_values=[struct.pack("!i", 1)], param_formats=[1], result_format=1
    )
    t_prep_bin_meta = _assert_pg_int4_field(h, t_prep_bin, "v", 1)
    h.check(t_prep_bin["rows"] == [[exp_bin_10]], f"prepared binary {val_stmt}: {t_prep_bin}")
    for k in ("name", "oid", "size", "mod", "table", "attribute"):
        h.check(
            t_prep_txt_meta[k] == desc_field[k] and t_prep_bin_meta[k] == desc_field[k],
            f"prepared {val_stmt} describe mismatch on {k}: desc={desc_field} txt={t_prep_txt_meta} bin={t_prep_bin_meta}",
        )

    # Unqualified catalog resolution (`pg_namespace`)
    ns_simple = h.pg_exec_ok(pg_a, "SELECT oid FROM pg_namespace WHERE nspname = 'public'")
    ns_simple_meta = _assert_pg_oid_field(h, ns_simple, "oid")
    h.check(
        len(ns_simple["rows_text"]) == 1
        and ns_simple["rows_text"][0][0] is not None
        and int(ns_simple["rows_text"][0][0]) > 0,
        f"pg_namespace simple: {ns_simple}",
    )

    ns_params = h.pg_exec_params(
        pg_a,
        "SELECT oid FROM pg_namespace WHERE nspname = 'public'",
        result_format=0,
    )
    ns_params_meta = _assert_pg_oid_field(h, ns_params, "oid")
    h.check(
        ns_params["rows_text"] == ns_simple["rows_text"],
        f"pg_namespace params mismatch: {ns_params} vs {ns_simple}",
    )

    h.check(h.pg_tx_status(pg_a) == "I", f"PG post-probe tx_status: {h.pg_tx_status(pg_a)}")
    return {
        "show_search_path": show_sp["rows_text"][0][0],
        "show_search_path_meta": show_sp_meta,
        "current_setting": cur_sp["rows_text"][0][0],
        "current_setting_meta": cur_sp_meta,
        "current_schema": cur_schema_simple["rows_text"][0][0],
        "current_schema_meta": pg_field_meta(cur_schema_simple)[0],
        "current_schemas_false": parsed_schemas_false,
        "current_schemas_false_raw": cur_schemas_simple["rows_text"][0][0],
        "current_schemas_false_meta": pg_field_meta(cur_schemas_simple)[0],
        "current_schemas_true": parsed_schemas_true,
        "current_schemas_true_raw": cur_schemas_simple["rows_text"][0][1],
        "current_schemas_true_meta": pg_field_meta(cur_schemas_simple)[1],
        "tx_status": h.pg_tx_status(pg_a),
        "table_simple": {
            "rows": t_simple["rows_text"],
            "raw_hex": t_simple["rows"][0][0],
            "command": t_simple["command"],
            "cmd_tuples": t_simple["cmd_tuples"],
            "field_meta": t_simple_meta,
        },
        "table_params_text": {
            "rows": t_params_txt["rows_text"],
            "raw_hex": t_params_txt["rows"][0][0],
            "command": t_params_txt["command"],
            "field_meta": t_params_txt_meta,
        },
        "table_params_binary": {
            "raw_hex": t_params_bin["rows"][0][0],
            "value": 10,
            "command": t_params_bin["command"],
            "field_meta": t_params_bin_meta,
        },
        "table_prepared_text": {
            "rows": t_prep_txt["rows_text"],
            "raw_hex": t_prep_txt["rows"][0][0],
            "command": t_prep_txt["command"],
            "field_meta": t_prep_txt_meta,
        },
        "table_prepared_binary": {
            "raw_hex": t_prep_bin["rows"][0][0],
            "value": 10,
            "command": t_prep_bin["command"],
            "field_meta": t_prep_bin_meta,
        },
        "pg_namespace_oid": {
            "rows": ns_simple["rows_text"],
            "simple_meta": ns_simple_meta,
            "params_meta": ns_params_meta,
        },
    }


def _probe_mysql(
    h: CoexistHarness,
    my_m: MysqlWireClient,
    expected_mode: str,
    target_db: str | None = None,
) -> dict[str, Any]:
    """Probe MySQL sql_mode readback (@@sql_mode + SHOW SESSION VARIABLES) and real
    double-quote parser behavior across COM_QUERY and COM_STMT_PREPARE/EXECUTE."""
    db_name = target_db or h.db_d

    mode_res = h.mysql_ok(my_m, "SELECT @@sql_mode")
    mode_col_meta = _assert_mysql_str_col(h, mode_res, "SELECT @@sql_mode")
    h.check(mode_res["rows"] == [[expected_mode]], f"SELECT @@sql_mode: {mode_res}")

    show_res = h.mysql_ok(my_m, "SHOW SESSION VARIABLES LIKE 'sql_mode'")
    h.check(
        show_res["warnings"] == 0 and show_res["rows"] == [["sql_mode", expected_mode]],
        f"SHOW SESSION VARIABLES LIKE 'sql_mode': {show_res}",
    )

    if expected_mode == "":
        lit_plain = h.mysql_ok(my_m, 'SELECT "abc"')
        lit_plain_meta = _assert_mysql_str_col(h, lit_plain, 'COM_QUERY SELECT "abc"')
        h.check(lit_plain["rows"] == [["abc"]], f'COM_QUERY SELECT "abc": {lit_plain}')

        prep = my_m.stmt_prepare('SELECT "abc"')
        h.check(
            bool(prep["ok"]) and prep["num_params"] == 0 and prep["num_columns"] == 1,
            f'COM_STMT_PREPARE SELECT "abc": {prep}',
        )
        stmt_id = prep["stmt_id"]
        try:
            lit_prep = my_m.stmt_execute(stmt_id)
            lit_prep_meta = _assert_mysql_str_col(h, lit_prep, 'COM_STMT SELECT "abc"')
            h.check(lit_prep["rows"] == [["abc"]], f'COM_STMT SELECT "abc": {lit_prep}')
            prep_obs = {
                "stmt_id": stmt_id,
                "rows": lit_prep["rows"],
                "warnings": lit_prep["warnings"],
                "status_flags": lit_prep["status_flags"],
                "column_meta": lit_prep_meta,
            }
        finally:
            my_m.stmt_close(stmt_id)

        probe_obs: dict[str, Any] = {
            "kind": "double_quote_string_literal",
            "plain": {
                "rows": lit_plain["rows"],
                "warnings": lit_plain["warnings"],
                "status_flags": lit_plain["status_flags"],
                "column_meta": lit_plain_meta,
            },
            "prepared": prep_obs,
        }
    else:
        h.check(expected_mode == "ANSI_QUOTES", f"unexpected expected_mode: {expected_mode!r}")
        ident_plain = h.mysql_ok(my_m, f'SELECT "v" FROM `{db_name}`.`t` WHERE id = 1')
        ident_plain_meta = _assert_mysql_int_col(h, ident_plain, "v")
        h.check(ident_plain["rows"] == [["10"]], f'COM_QUERY SELECT "v": {ident_plain}')

        prep = my_m.stmt_prepare(f'SELECT "v" FROM `{db_name}`.`t` WHERE id = ?')
        h.check(
            bool(prep["ok"]) and prep["num_params"] == 1 and prep["num_columns"] == 1,
            f'COM_STMT_PREPARE SELECT "v": {prep}',
        )
        stmt_id = prep["stmt_id"]
        try:
            ident_prep = my_m.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
            ident_prep_meta = _assert_mysql_int_col(h, ident_prep, "v")
            h.check(ident_prep["rows"] == [["10"]], f'COM_STMT SELECT "v": {ident_prep}')
            prep_obs = {
                "stmt_id": stmt_id,
                "param_types": [MYSQL_TYPE_LONG],
                "param_values": [1],
                "rows": ident_prep["rows"],
                "warnings": ident_prep["warnings"],
                "status_flags": ident_prep["status_flags"],
                "param_defs": prep["param_defs"],
                "column_meta": ident_prep_meta,
            }
        finally:
            my_m.stmt_close(stmt_id)

        # Under ANSI_QUOTES, bare `"abc"` is parsed as an identifier -> 1054/42S22.
        unres_raw = my_m.query('SELECT "abc"')
        unres_err = _assert_mysql_error(
            h, unres_raw, 1054, "42S22", 'COM_QUERY SELECT "abc" under ANSI_QUOTES'
        )
        # Confirm connection stays healthy right after the 1054 error.
        post_err_ok = h.mysql_ok(my_m, "SELECT 1")
        h.check(post_err_ok["rows"] == [["1"]], f"post-1054 health query: {post_err_ok}")

        probe_obs = {
            "kind": "double_quote_identifier",
            "plain": {
                "rows": ident_plain["rows"],
                "warnings": ident_plain["warnings"],
                "status_flags": ident_plain["status_flags"],
                "column_meta": ident_plain_meta,
            },
            "prepared": prep_obs,
            "unknown_col_check": unres_err,
        }

    return {
        "sql_mode": mode_res["rows"][0][0],
        "sql_mode_col_meta": mode_col_meta,
        "show_variables_rows": show_res["rows"],
        "show_variables_meta": mysql_col_meta(show_res),
        "status_flags": mode_res["status_flags"],
        "warnings": mode_res["warnings"],
        "probe": probe_obs,
    }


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
        f"WHERE TABLE_SCHEMA IN ('{h.db_d}', '{h.db_e}') AND TABLE_NAME = 't' "
        "ORDER BY TABLE_SCHEMA",
    )
    h.check(
        my_cat["rows"] == sorted([[h.db_d, "t"], [h.db_e, "t"]]),
        f"MySQL catalog mapping mismatch: {my_cat}",
    )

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


def _collect_wire_describe_evidence(h: CoexistHarness) -> None:
    """Capture wire-level ParameterDescription & RowDescription across PG v3.0 and v3.2."""
    for proto_ver, label in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
        wire = h.open_pg_wire(dbname=h.db_d, version=proto_ver)
        try:
            wire.send_msg(
                b"P",
                build_parse(
                    "w_t9_sel",
                    "SELECT v FROM t WHERE id = $1::int4",
                    [OID_INT4],
                ),
            )
            wire.send_msg(b"D", build_describe("S", "w_t9_sel"))
            wire.send_msg(b"C", build_close("S", "w_t9_sel"))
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
                f"t9_pg_wire_describe_{label}",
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
    """Replay full search_path toggling, active schema resolution, unqualified user table
    & pg_namespace probes, invalid SET search_path TO (42601), and RESET search_path on
    real PG reference using a dedicated table dropped and verified absent in finally."""
    pg_ref = h.open_pg_reference()
    if pg_ref is None:
        return None, False

    ref_table = f"pg20_ref_t9_{h.server_pid}_{h.pg_port}"
    ref_stmt = f"ref_t9_val_{h.server_pid}"
    created = False
    try:
        initial_sp = h.pg_exec_ok(pg_ref, "SHOW search_path")["rows_text"][0][0]
        initial_schema = h.pg_exec_ok(pg_ref, "SELECT current_schema()")["rows_text"][0][0]

        h.pg_exec_ok(pg_ref, f"CREATE TABLE public.{ref_table} (id INT PRIMARY KEY, v INT)")
        created = True
        h.pg_exec_ok(pg_ref, f"INSERT INTO public.{ref_table} VALUES (1, 10)")

        set_pub = h.pg_exec_ok(pg_ref, "SET search_path TO public")
        h.check(set_pub["status"] == PGRES_COMMAND_OK and set_pub["command"] == "SET", f"PG ref SET public: {set_pub}")

        prep = h.pg_prepare(
            pg_ref, ref_stmt, f"SELECT v FROM {ref_table} WHERE id = $1::int4", [OID_INT4]
        )
        h.check(prep["status"] == PGRES_COMMAND_OK, f"PG ref prepare: {prep}")
        desc = h.pg_describe_prepared(pg_ref, ref_stmt)
        h.check(desc["status"] == PGRES_COMMAND_OK and len(desc["fields"]) == 1, f"PG ref desc: {desc}")
        desc_field = pg_field_meta(desc)[0]

        pub_obs = _probe_pg(h, pg_ref, "public", ref_stmt, desc_field, table_name=ref_table)

        set_cat = h.pg_exec_ok(pg_ref, "SET search_path TO pg_catalog, public")
        h.check(
            set_cat["status"] == PGRES_COMMAND_OK and set_cat["command"] == "SET",
            f"PG ref SET pg_catalog, public: {set_cat}",
        )
        cat_obs = _probe_pg(
            h, pg_ref, "pg_catalog, public", ref_stmt, desc_field, table_name=ref_table
        )

        bad_raw = h.pg_exec(pg_ref, "SET search_path TO")
        bad_err = _assert_pg_error(h, bad_raw, "42601", "PG ref SET search_path TO")
        h.check(h.pg_tx_status(pg_ref) == "I", f"PG ref post-42601 tx_status: {h.pg_tx_status(pg_ref)}")
        after_bad_obs = _probe_pg(
            h, pg_ref, "pg_catalog, public", ref_stmt, desc_field, table_name=ref_table
        )

        reset_obs = h.pg_exec_ok(pg_ref, "RESET search_path")
        h.check(
            reset_obs["status"] == PGRES_COMMAND_OK and reset_obs["command"] == "RESET",
            f"PG ref RESET search_path: {reset_obs}",
        )
        post_reset_sp = h.pg_exec_ok(pg_ref, "SHOW search_path")["rows_text"][0][0]
        post_reset_schema = h.pg_exec_ok(pg_ref, "SELECT current_schema()")["rows_text"][0][0]
        h.check(
            post_reset_sp == initial_sp,
            f"PG ref RESET search_path mismatch: got={post_reset_sp!r} expected={initial_sp!r}",
        )
        h.check(
            post_reset_schema == initial_schema,
            f"PG ref RESET current_schema mismatch: got={post_reset_schema!r} expected={initial_schema!r}",
        )
        post_reset_prep = h.pg_exec_prepared(
            pg_ref, ref_stmt, param_values=["1"], param_formats=[0], result_format=0
        )
        h.check(
            post_reset_prep["status"] == PGRES_TUPLES_OK
            and post_reset_prep["rows_text"] == [["10"]],
            f"PG ref prepared after RESET: {post_reset_prep}",
        )

        exact_pg = h.mark_pg_reference_replayed("t9_pg_reference_replay")
        results = {
            "table": ref_table,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": exact_pg,
            "initial_search_path": initial_sp,
            "initial_current_schema": initial_schema,
            "set_command": set_pub["command"],
            "reset_command": reset_obs["command"],
            "describe_field": desc_field,
            "public": pub_obs,
            "pg_catalog_public": cat_obs,
            "invalid_empty": bad_err,
            "after_invalid": after_bad_obs,
            "after_reset": {
                "show_search_path": post_reset_sp,
                "current_schema": post_reset_schema,
                "prepared_rows": post_reset_prep["rows_text"],
            },
        }
        h.record_stage(
            "t9_reference",
            "pg_search_path_replay",
            "pg",
            results,
            capability=CAPABILITY,
        )
        return results, exact_pg
    finally:
        if h.pg_tx_status(pg_ref) in ("T", "E"):
            h.pg_exec(pg_ref, "ROLLBACK")
        try:
            h.pg_exec(pg_ref, "RESET search_path")
        except Exception as err:
            h.cleanup_errors.append(f"t9_pg_ref_reset: {err}")
        if created:
            try:
                h.pg_exec_ok(pg_ref, f"DROP TABLE IF EXISTS public.{ref_table}")
                check_drop = h.pg_exec_ok(
                    pg_ref,
                    f"SELECT tablename FROM pg_tables WHERE schemaname = 'public' AND tablename = '{ref_table}'",
                )
                if check_drop["rows_text"] != []:
                    h.cleanup_errors.append(f"t9_pg_ref table not dropped: {ref_table}")
            except Exception as err:
                h.cleanup_errors.append(f"t9_pg_ref cleanup failed: {err}")
        h.close_pg(pg_ref)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay MySQL sql_mode toggling ('', 'ANSI_QUOTES'), double-quote probes across
    COM_QUERY & COM_STMT, 1054/42S22 unknown column, and 1231/42000 invalid sql_mode on
    real MySQL 8 reference using a dedicated database dropped and verified absent."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None

    ref_db = f"pg20_ref_t9_{h.server_pid}_{h.mysql_port}"
    orig_mode = h.mysql_ok(my_ref, "SELECT @@sql_mode")["rows"][0][0] or ""
    created = False
    try:
        h.mysql_ok(my_ref, f"CREATE DATABASE `{ref_db}`")
        created = True
        h.mysql_ok(my_ref, f"CREATE TABLE `{ref_db}`.`t` (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref, f"INSERT INTO `{ref_db}`.`t` VALUES (1, 10)")

        h.mysql_ok(my_ref, "SET SESSION sql_mode = ''")
        empty_obs = _probe_mysql(h, my_ref, "", target_db=ref_db)

        h.mysql_ok(my_ref, "SET SESSION sql_mode = 'ANSI_QUOTES'")
        ansi_obs = _probe_mysql(h, my_ref, "ANSI_QUOTES", target_db=ref_db)

        bad_raw = my_ref.query("SET SESSION sql_mode = 'INVALID_COEXIST_MODE'")
        bad_err = _assert_mysql_error(
            h, bad_raw, 1231, "42000", "MySQL ref SET SESSION sql_mode invalid"
        )
        after_bad_obs = _probe_mysql(h, my_ref, "ANSI_QUOTES", target_db=ref_db)

        h.mysql_ok(my_ref, "SET SESSION sql_mode = ''")
        after_restore_obs = _probe_mysql(h, my_ref, "", target_db=ref_db)

        h.mark_mysql_reference_replayed("t9_mysql_reference_replay")
        results = {
            "database": ref_db,
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "orig_sql_mode": orig_mode,
            "empty_mode": empty_obs,
            "ansi_quotes_mode": ansi_obs,
            "invalid_mode": bad_err,
            "after_invalid": after_bad_obs,
            "after_restore_empty": after_restore_obs,
        }
        h.record_stage(
            "t9_reference",
            "mysql_sql_mode_replay",
            "mysql",
            results,
            capability=CAPABILITY,
        )
        return results
    finally:
        try:
            my_ref.query(f"SET SESSION sql_mode = '{orig_mode}'")
        except Exception as err:
            h.cleanup_errors.append(f"t9_my_ref_reset: {err}")
        if created:
            try:
                h.mysql_ok(my_ref, f"DROP DATABASE IF EXISTS `{ref_db}`")
                chk = h.mysql_ok(
                    my_ref,
                    "SELECT SCHEMA_NAME FROM information_schema.schemata "
                    f"WHERE SCHEMA_NAME = '{ref_db}'",
                )
                if chk["rows"]:
                    h.cleanup_errors.append(f"t9_my_ref db still exists: {ref_db}")
            except Exception as err:
                h.cleanup_errors.append(f"t9_my_ref cleanup failed: {err}")
        h.close_mysql(my_ref)


def _compare_pg_probe_with_ref(
    h: CoexistHarness,
    local_probe: dict[str, Any],
    ref_probe: dict[str, Any],
    label: str,
) -> dict[str, Any]:
    for key in (
        "show_search_path",
        "current_setting",
        "current_schema",
        "current_schemas_false",
        "current_schemas_true",
        "tx_status",
    ):
        h.check(
            local_probe[key] == ref_probe[key],
            f"{label}: PG {key} mismatch: local={local_probe[key]!r} ref={ref_probe[key]!r}",
        )
    for meta_key in ("show_search_path_meta", "current_setting_meta"):
        for fkey in ("name", "oid", "format"):
            h.check(
                local_probe[meta_key][fkey] == ref_probe[meta_key][fkey],
                f"{label}: PG {meta_key}.{fkey} mismatch: local={local_probe[meta_key]} ref={ref_probe[meta_key]}",
            )
    for tbl_key in ("table_simple", "table_params_text", "table_prepared_text"):
        h.check(
            local_probe[tbl_key]["rows"] == ref_probe[tbl_key]["rows"],
            f"{label}: PG {tbl_key} rows mismatch: local={local_probe[tbl_key]} ref={ref_probe[tbl_key]}",
        )
        for fkey in ("name", "oid", "size", "format"):
            h.check(
                local_probe[tbl_key]["field_meta"][fkey] == ref_probe[tbl_key]["field_meta"][fkey],
                f"{label}: PG {tbl_key} meta.{fkey} mismatch",
            )
    for bin_key in ("table_params_binary", "table_prepared_binary"):
        h.check(
            local_probe[bin_key]["raw_hex"] == ref_probe[bin_key]["raw_hex"],
            f"{label}: PG {bin_key} binary hex mismatch",
        )
        for fkey in ("name", "oid", "size", "format"):
            h.check(
                local_probe[bin_key]["field_meta"][fkey] == ref_probe[bin_key]["field_meta"][fkey],
                f"{label}: PG {bin_key} meta.{fkey} mismatch",
            )
    for fkey in ("name", "oid", "size", "format"):
        h.check(
            local_probe["pg_namespace_oid"]["simple_meta"][fkey]
            == ref_probe["pg_namespace_oid"]["simple_meta"][fkey],
            f"{label}: PG pg_namespace meta.{fkey} mismatch",
        )

    deltas: dict[str, Any] = {}
    for k in ("mod", "table", "attribute"):
        if local_probe["table_simple"]["field_meta"][k] != ref_probe["table_simple"]["field_meta"][k]:
            deltas[f"table_simple.{k}"] = {
                "local": local_probe["table_simple"]["field_meta"][k],
                "ref": ref_probe["table_simple"]["field_meta"][k],
            }
    for k in ("oid", "size"):
        if local_probe["current_schema_meta"][k] != ref_probe["current_schema_meta"][k]:
            deltas[f"current_schema.{k}"] = {
                "local": local_probe["current_schema_meta"][k],
                "ref": ref_probe["current_schema_meta"][k],
            }
        if local_probe["current_schemas_false_meta"][k] != ref_probe["current_schemas_false_meta"][k]:
            deltas[f"current_schemas.{k}"] = {
                "local": local_probe["current_schemas_false_meta"][k],
                "ref": ref_probe["current_schemas_false_meta"][k],
            }
    for raw_key in ("current_schemas_false_raw", "current_schemas_true_raw"):
        if local_probe[raw_key] != ref_probe[raw_key]:
            deltas[raw_key] = {
                "local": local_probe[raw_key],
                "ref": ref_probe[raw_key],
            }
    return {"core_match": True, "metadata_deltas": deltas}


def _compare_mysql_probe_with_ref(
    h: CoexistHarness,
    local_probe: dict[str, Any],
    ref_probe: dict[str, Any],
    label: str,
) -> dict[str, Any]:
    h.check(
        local_probe["sql_mode"] == ref_probe["sql_mode"],
        f"{label}: MySQL sql_mode mismatch: local={local_probe['sql_mode']!r} ref={ref_probe['sql_mode']!r}",
    )
    h.check(
        local_probe["show_variables_rows"] == ref_probe["show_variables_rows"],
        f"{label}: MySQL SHOW VARIABLES mismatch",
    )
    lp = local_probe["probe"]
    rp = ref_probe["probe"]
    h.check(lp["kind"] == rp["kind"], f"{label}: MySQL probe kind mismatch")
    h.check(lp["plain"]["rows"] == rp["plain"]["rows"], f"{label}: MySQL plain rows mismatch")
    h.check(lp["prepared"]["rows"] == rp["prepared"]["rows"], f"{label}: MySQL prepared rows mismatch")

    deltas: dict[str, Any] = {}
    if lp["kind"] == "double_quote_identifier":
        for path in ("plain", "prepared"):
            for ck in ("name", "type_code", "charset", "decimals"):
                h.check(
                    lp[path]["column_meta"][ck] == rp[path]["column_meta"][ck],
                    f"{label}: MySQL {path} col.{ck} mismatch: local={lp[path]['column_meta']} ref={rp[path]['column_meta']}",
                )
            for ck in ("length", "flags"):
                if lp[path]["column_meta"][ck] != rp[path]["column_meta"][ck]:
                    deltas[f"{path}.{ck}"] = {
                        "local": lp[path]["column_meta"][ck],
                        "ref": rp[path]["column_meta"][ck],
                    }
        h.check(
            lp["unknown_col_check"]["error_code"] == rp["unknown_col_check"]["error_code"]
            and lp["unknown_col_check"]["sqlstate"] == rp["unknown_col_check"]["sqlstate"],
            f"{label}: MySQL 1054/42S22 mismatch: local={lp['unknown_col_check']} ref={rp['unknown_col_check']}",
        )
    else:
        for path in ("plain", "prepared"):
            for ck in ("type_code", "charset", "length", "flags"):
                if lp[path]["column_meta"][ck] != rp[path]["column_meta"][ck]:
                    deltas[f"{path}.{ck}"] = {
                        "local": lp[path]["column_meta"][ck],
                        "ref": rp[path]["column_meta"][ck],
                    }
    return {"core_match": True, "metadata_deltas": deltas}


def _compare_with_references(
    h: CoexistHarness,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    local_pg_public: dict[str, Any],
    local_pg_cat_pub: dict[str, Any],
    local_my_empty: dict[str, Any],
    local_my_ansi: dict[str, Any],
    *,
    local_pg_err: dict[str, Any] | None = None,
    local_my_err: dict[str, Any] | None = None,
    label: str = "",
) -> dict[str, Any]:
    diff: dict[str, Any] = {"pg": "missing", "mysql": "missing"}
    if pg_ref is not None:
        pub_cmp = _compare_pg_probe_with_ref(
            h, local_pg_public, pg_ref["public"], f"{label}/pg_public"
        )
        cat_cmp = _compare_pg_probe_with_ref(
            h, local_pg_cat_pub, pg_ref["pg_catalog_public"], f"{label}/pg_catalog_public"
        )
        err_match = None
        if local_pg_err is not None:
            h.check(
                local_pg_err["sqlstate"] == pg_ref["invalid_empty"]["sqlstate"],
                f"{label}: PG invalid SQLSTATE mismatch: local={local_pg_err} ref={pg_ref['invalid_empty']}",
            )
            err_match = True
        diff["pg"] = {
            "compared": True,
            "server_version_num": pg_ref["server_version_num"],
            "exact_target_180006": pg_ref["exact_target_180006"],
            "public": pub_cmp,
            "pg_catalog_public": cat_cmp,
            "invalid_sqlstate_match": err_match,
        }
    if my_ref is not None:
        empty_cmp = _compare_mysql_probe_with_ref(
            h, local_my_empty, my_ref["empty_mode"], f"{label}/mysql_empty"
        )
        ansi_cmp = _compare_mysql_probe_with_ref(
            h, local_my_ansi, my_ref["ansi_quotes_mode"], f"{label}/mysql_ansi"
        )
        err_match = None
        if local_my_err is not None:
            h.check(
                local_my_err["error_code"] == my_ref["invalid_mode"]["error_code"]
                and local_my_err["sqlstate"] == my_ref["invalid_mode"]["sqlstate"],
                f"{label}: MySQL invalid sql_mode mismatch: local={local_my_err} ref={my_ref['invalid_mode']}",
            )
            err_match = True
        diff["mysql"] = {
            "compared": True,
            "version": my_ref["version"],
            "empty_mode": empty_cmp,
            "ansi_quotes_mode": ansi_cmp,
            "invalid_error_match": err_match,
        }
    return diff


def _verify_independent_cleanup_observers(
    h: CoexistHarness, expected_orig_sql_mode: str
) -> dict[str, Any]:
    """Open fresh independent PG & MySQL connections after suite completion to confirm
    business/sentinel tables and default dialect settings are clean."""
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql()
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        pg_sp = h.pg_exec_ok(pg_obs, "SHOW search_path")["rows_text"][0][0]
        pg_schema = h.pg_exec_ok(pg_obs, "SELECT current_schema()")["rows_text"][0][0]
        pg_d = h.pg_read_ordered_rows(pg_obs, "public.t")
        my_mode = h.mysql_ok(my_obs, "SELECT @@sql_mode")["rows"][0][0] or ""
        my_d = h.mysql_read_ordered_rows(my_obs, h.db_d, "t")
        my_e = h.mysql_read_ordered_rows(my_obs, h.db_e, "t")

        h.check(pg_sp == "public", f"independent PG default search_path: {pg_sp!r}")
        h.check(pg_schema == "public", f"independent PG default current_schema: {pg_schema!r}")
        h.check(pg_d["rows_text"] == [["1", "10"]], f"independent PG D.t: {pg_d}")
        h.check(
            my_mode == expected_orig_sql_mode,
            f"independent MySQL default sql_mode: got={my_mode!r} expected={expected_orig_sql_mode!r}",
        )
        h.check(my_d["rows"] == [["1", "10"]], f"independent MySQL D.t: {my_d}")
        h.check(my_e["rows"] == [["1", "90"]], f"independent MySQL E.t: {my_e}")
        return {
            "pg_backend_pid": h.pq.backend_pid(pg_obs),
            "pg_tx_status": h.pg_tx_status(pg_obs),
            "pg_search_path": pg_sp,
            "pg_current_schema": pg_schema,
            "pg_d_ordered": pg_d,
            "mysql_connection_id": my_obs.connection_id,
            "mysql_sql_mode": my_mode,
            "mysql_d_ordered": my_d,
            "mysql_e_ordered": my_e,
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
    business_case_ids: list[str],
) -> None:
    identity = _verify_mapping_and_identity(h, pg_a, my_m, mode_name)

    val_stmt = f"t9_val_{mode_name.replace('.', '_')}"
    prep = h.pg_prepare(
        pg_a, val_stmt, "SELECT v FROM t WHERE id = $1::int4", param_types=[OID_INT4]
    )
    h.check(prep["status"] == PGRES_COMMAND_OK, f"PG prepare {val_stmt}: {prep}")
    desc = h.pg_describe_prepared(pg_a, val_stmt)
    h.check(
        desc["status"] == PGRES_COMMAND_OK and len(desc["fields"]) == 1,
        f"PG describe {val_stmt}: {desc}",
    )
    desc_field = pg_field_meta(desc)[0]
    h.check(
        desc_field["name"] == "v"
        and desc_field["oid"] == OID_INT4
        and desc_field["size"] == 4,
        f"PG describe {val_stmt} field: {desc_field}",
    )

    try:
        # =====================================================================
        # 1. A -> M -> A sequence
        # =====================================================================
        ama_cid = f"t9_order_a_m_a_{mode_name}"
        h.record_stage(ama_cid, "init_and_mapping", "dual", identity, capability=CAPABILITY)

        set_pub = h.pg_exec_ok(pg_a, "SET search_path TO public")
        h.check(set_pub["command"] == "SET", f"A->M->A SET public cmd: {set_pub}")
        h.mysql_ok(my_m, "SET SESSION sql_mode = ''")
        ama_0 = {
            "pg": _probe_pg(h, pg_a, "public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, ""),
        }
        h.record_stage(ama_cid, "step0_baseline", "dual", ama_0, capability=CAPABILITY)

        set_cat = h.pg_exec_ok(pg_a, "SET search_path TO pg_catalog, public")
        h.check(set_cat["command"] == "SET", f"A->M->A SET pg_catalog, public cmd: {set_cat}")
        ama_1 = {
            "pg": _probe_pg(h, pg_a, "pg_catalog, public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, ""),
        }
        h.record_stage(
            ama_cid, "step1_a_pg_catalog_public", "dual", ama_1, capability=CAPABILITY
        )

        h.mysql_ok(my_m, "SET SESSION sql_mode = 'ANSI_QUOTES'")
        ama_2 = {
            "pg": _probe_pg(h, pg_a, "pg_catalog, public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, "ANSI_QUOTES"),
        }
        h.record_stage(ama_cid, "step2_m_ansi_quotes", "dual", ama_2, capability=CAPABILITY)

        set_pub2 = h.pg_exec_ok(pg_a, "SET search_path TO public")
        h.check(set_pub2["command"] == "SET", f"A->M->A SET public2 cmd: {set_pub2}")
        ama_3 = {
            "pg": _probe_pg(h, pg_a, "public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, "ANSI_QUOTES"),
        }
        sentinel_ama = h.mysql_read_ordered_rows(my_m, h.db_e, "t")
        h.check(sentinel_ama["rows"] == [["1", "90"]], f"A->M->A sentinel E.t: {sentinel_ama}")
        h.record_stage(ama_cid, "step3_a_public", "dual", ama_3, capability=CAPABILITY)

        ama_diff = _compare_with_references(
            h,
            pg_ref,
            my_ref,
            ama_0["pg"],
            ama_2["pg"],
            ama_1["mysql"],
            ama_3["mysql"],
            label=ama_cid,
        )
        h.record_case(
            ama_cid,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "identity": identity,
                "describe_field": desc_field,
                "step0_baseline": ama_0,
                "step1_a_pg_catalog_public": ama_1,
                "step2_m_ansi_quotes": ama_2,
                "step3_a_public": ama_3,
                "sentinel_e": sentinel_ama,
                "reference_diff": ama_diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        business_case_ids.append(ama_cid)

        # =====================================================================
        # 2. M -> A -> M sequence
        # =====================================================================
        mam_cid = f"t9_order_m_a_m_{mode_name}"
        h.pg_exec_ok(pg_a, "SET search_path TO public")
        h.mysql_ok(my_m, "SET SESSION sql_mode = ''")
        mam_0 = {
            "pg": _probe_pg(h, pg_a, "public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, ""),
        }
        h.record_stage(mam_cid, "step0_baseline", "dual", mam_0, capability=CAPABILITY)

        h.mysql_ok(my_m, "SET SESSION sql_mode = 'ANSI_QUOTES'")
        mam_1 = {
            "pg": _probe_pg(h, pg_a, "public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, "ANSI_QUOTES"),
        }
        h.record_stage(mam_cid, "step1_m_ansi_quotes", "dual", mam_1, capability=CAPABILITY)

        h.pg_exec_ok(pg_a, "SET search_path TO pg_catalog, public")
        mam_2 = {
            "pg": _probe_pg(h, pg_a, "pg_catalog, public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, "ANSI_QUOTES"),
        }
        h.record_stage(
            mam_cid, "step2_a_pg_catalog_public", "dual", mam_2, capability=CAPABILITY
        )

        h.mysql_ok(my_m, "SET SESSION sql_mode = ''")
        mam_3 = {
            "pg": _probe_pg(h, pg_a, "pg_catalog, public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, ""),
        }
        sentinel_mam = h.mysql_read_ordered_rows(my_m, h.db_e, "t")
        h.check(sentinel_mam["rows"] == [["1", "90"]], f"M->A->M sentinel E.t: {sentinel_mam}")
        h.record_stage(mam_cid, "step3_m_empty", "dual", mam_3, capability=CAPABILITY)

        mam_diff = _compare_with_references(
            h,
            pg_ref,
            my_ref,
            mam_1["pg"],
            mam_3["pg"],
            mam_3["mysql"],
            mam_2["mysql"],
            label=mam_cid,
        )
        h.record_case(
            mam_cid,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "step0_baseline": mam_0,
                "step1_m_ansi_quotes": mam_1,
                "step2_a_pg_catalog_public": mam_2,
                "step3_m_empty": mam_3,
                "sentinel_e": sentinel_mam,
                "reference_diff": mam_diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        business_case_ids.append(mam_cid)

        # =====================================================================
        # 3. Dialect-native invalid values preserve existing state & recover
        # =====================================================================
        inv_cid = f"t9_invalid_settings_recovery_{mode_name}"
        h.pg_exec_ok(pg_a, "SET search_path TO pg_catalog, public")
        h.mysql_ok(my_m, "SET SESSION sql_mode = 'ANSI_QUOTES'")
        inv_baseline = {
            "pg": _probe_pg(h, pg_a, "pg_catalog, public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, "ANSI_QUOTES"),
        }
        h.record_stage(inv_cid, "baseline", "dual", inv_baseline, capability=CAPABILITY)

        pg_bad_raw = h.pg_exec(pg_a, "SET search_path TO")
        pg_bad = _assert_pg_error(h, pg_bad_raw, "42601", f"{inv_cid} SET search_path TO")
        h.check(h.pg_tx_status(pg_a) == "I", f"{inv_cid} PG tx_status after 42601")
        after_pg_bad = {
            "pg": _probe_pg(h, pg_a, "pg_catalog, public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, "ANSI_QUOTES"),
        }
        h.record_stage(
            inv_cid,
            "after_pg_invalid_42601",
            "dual",
            {"pg_error": pg_bad, "observed": after_pg_bad},
            capability=CAPABILITY,
        )

        my_bad_raw = my_m.query("SET SESSION sql_mode = 'INVALID_COEXIST_MODE'")
        my_bad = _assert_mysql_error(
            h, my_bad_raw, 1231, "42000", f"{inv_cid} SET SESSION sql_mode invalid"
        )
        after_my_bad = {
            "pg": _probe_pg(h, pg_a, "pg_catalog, public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, "ANSI_QUOTES"),
        }
        h.record_stage(
            inv_cid,
            "after_mysql_invalid_1231",
            "dual",
            {"mysql_error": my_bad, "observed": after_my_bad},
            capability=CAPABILITY,
        )

        # Restore defaults and verify clean recovery across both entries.
        reset_sp = h.pg_exec_ok(pg_a, "RESET search_path")
        h.check(reset_sp["command"] == "RESET", f"{inv_cid} RESET search_path cmd: {reset_sp}")
        h.mysql_ok(my_m, "SET SESSION sql_mode = ''")
        after_reset = {
            "pg": _probe_pg(h, pg_a, "public", val_stmt, desc_field),
            "mysql": _probe_mysql(h, my_m, ""),
        }
        sentinel_inv = h.mysql_read_ordered_rows(my_m, h.db_e, "t")
        h.check(sentinel_inv["rows"] == [["1", "90"]], f"{inv_cid} sentinel E.t: {sentinel_inv}")
        h.record_stage(
            inv_cid,
            "after_reset_recovery",
            "dual",
            {"reset_command": reset_sp["command"], "observed": after_reset, "sentinel_e": sentinel_inv},
            capability=CAPABILITY,
        )

        inv_diff = _compare_with_references(
            h,
            pg_ref,
            my_ref,
            after_reset["pg"],
            after_my_bad["pg"],
            after_reset["mysql"],
            after_pg_bad["mysql"],
            local_pg_err=pg_bad,
            local_my_err=my_bad,
            label=inv_cid,
        )
        h.record_case(
            inv_cid,
            {
                "pg_protocol_mode": mode_name,
                "pg_protocol_version": h.pq.protocol_version(pg_a),
                "pg_bad_error": pg_bad,
                "after_pg_bad": after_pg_bad,
                "mysql_bad_error": my_bad,
                "after_mysql_bad": after_my_bad,
                "reset_command": reset_sp["command"],
                "after_reset": after_reset,
                "sentinel_e": sentinel_inv,
                "reference_diff": inv_diff,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        business_case_ids.append(inv_cid)
    finally:
        try:
            h.pg_exec_ok(pg_a, "RESET search_path")
        except Exception as err:
            h.cleanup_errors.append(f"t9_reset_search_path: {err}")
        try:
            my_m.query("SET SESSION sql_mode = ''")
        except Exception as err:
            h.cleanup_errors.append(f"t9_reset_sql_mode: {err}")
        try:
            h.pg_exec_ok(pg_a, f"DEALLOCATE {val_stmt}")
        except Exception as err:
            h.cleanup_errors.append(f"t9_deallocate: {err}")


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "pg20_09_dialect_settings",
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
        orig_sql_mode = h.mysql_ok(my_m, "SELECT @@sql_mode")["rows"][0][0] or ""
        try:
            for mode_name, extra_params in h.protocol_modes():
                pg_a = h.open_pg(dbname=db_d, extra_params=extra_params)
                try:
                    h.configure_rc_isolation(pg_a, my_m)
                    h.reset_business_rows(my_m, d_val=10, e_val=90)
                    _run_mode_suite(
                        h,
                        mode_name,
                        pg_a,
                        my_m,
                        pg_ref_results,
                        my_ref_results,
                        both_refs_replayed,
                        both_refs_exact,
                        business_case_ids,
                    )
                finally:
                    h.close_pg(pg_a)
        finally:
            try:
                my_m.query(f"SET SESSION sql_mode = '{orig_sql_mode}'")
                h.reset_business_rows(my_m, d_val=10, e_val=90)
                final_d = h.mysql_ok(my_m, f"SELECT v FROM `{db_d}`.`t` WHERE id = 1")
                final_e = h.mysql_ok(my_m, f"SELECT v FROM `{db_e}`.`t` WHERE id = 1")
                h.check(
                    final_d["rows"] == [["10"]] and final_e["rows"] == [["90"]],
                    f"final rows check: d={final_d} e={final_e}",
                )
            except Exception as err:
                h.cleanup_errors.append(f"t9_final_cleanup: {err}")
            h.close_mysql(my_m)

        final_obs = _verify_independent_cleanup_observers(h, orig_sql_mode)
        h.mark_cleanup_verified(business_case_ids)
        h.record_case(
            "t9_final_cleanup_check",
            final_obs,
            category="cleanup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )


if __name__ == "__main__":
    main()
