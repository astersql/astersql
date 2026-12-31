# Copyright 2026 AsterSQL.
"""Task 11: Session setting commit/rollback lifecycle across PG and MySQL on one server.

Verifies over real dual-entry TCP listeners (system libpq + RawPgWire + real MySQL wire):
- Captures full same-server session identity (PID, ports, backend_pid/connection_id, role,
  encoding, timezone, search_path, sql_mode, isolation level) and verifies `public.t` <-> `D.t`
  mapping (`[(1, 10)]`) with sentinel `E.t` (`[(1, 90)]`) under READ COMMITTED / autocommit=1.
- PG `SET SESSION search_path` inside `BEGIN` (across libpq `default`/`3.0`/`3.2` x Simple &
  Extended paths, plus separate RawPgWire `3.0`/`3.2` Parse/Describe/Bind/Execute/Sync):
  * `COMMIT` persists the new `search_path` and distinguishable query behavior
    (`SHOW search_path`, `SELECT current_schema()`, unqualified `SELECT id, v FROM t ORDER BY id`).
  * `ROLLBACK` restores the pre-`BEGIN` `search_path` and query behavior.
  * Failed transaction (`42601` via `SET SESSION search_path TO NULL` AND `42P01` via
    unqualified `t` lookup when `search_path = 'pg_catalog'`) transitions to `E`, rejects
    further commands with `25P02`, leaves PG peer B and MySQL M unaffected, and `ROLLBACK`
    restores the pre-`BEGIN` `search_path` and query behavior.
  * `RESET search_path` restores `'public'`.
- MySQL `SET SESSION sql_mode` (`ANSI_QUOTES` and `HIGH_NOT_PRECEDENCE`) inside `BEGIN`
  (over `COM_QUERY` and `COM_STMT_PREPARE/EXECUTE`):
  * Persists across BOTH `COMMIT` and `ROLLBACK` (native MySQL semantics, not forced to match PG).
  * Distinguishable quote-parsing probe: `SELECT "v" FROM D.t WHERE id = 1` evaluates `"v"` as a
    string literal `'v'` under `sql_mode = ''` and as column identifier `v` (`10`) under
    `sql_mode = 'ANSI_QUOTES'`, both in `COM_QUERY` and `COM_STMT_EXECUTE`.
  * Invalid `sql_mode` returns MySQL `1231 / 42000` with zero pseudo-success frames, retains the
    prior value, leaves peer M2 and PG A unaffected, and recovers cleanly.
- True `A -> M -> A` and `M -> A -> M` alternations: each step mutates ONLY ONE side and verifies
  both sides' settings and distinguishable behavioral queries plus peer isolation (A, B, M, M2).
- Dual-connection PG 18 and MySQL 8 reference replay & differential checks (values, metadata,
  SQLSTATE / error codes, and behavioral probes), plus independent-connection cleanup verification.
"""
from __future__ import annotations

import json
from pathlib import Path
import sys
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg20_coexist_common import (  # noqa: E402
    MYSQL_TYPE_LONG,
    OID_INT4,
    OID_TEXT,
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
    parse_row_desc,
    pg_field_meta,
)

CAPABILITY = "SESSION-IDENTITY.set_session_lifecycle"
TASK_ID = "pg20_11_set_session"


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


def _pg_exec_stmt(
    h: CoexistHarness, conn: Any, sql: str, *, extended: bool, stage: str
) -> dict[str, Any]:
    if extended:
        obs = h.pg_exec_params(conn, sql)
        h.check(
            obs["status"] in (PGRES_COMMAND_OK, PGRES_TUPLES_OK),
            f"{stage}: PG extended failed for {sql!r}: {obs}",
        )
        return obs
    obs = h.pg_exec(conn, sql)
    h.check(
        obs["status"] in (PGRES_COMMAND_OK, PGRES_TUPLES_OK),
        f"{stage}: PG simple failed for {sql!r}: {obs}",
    )
    return obs


def _pg_exec_expect_err(
    h: CoexistHarness,
    conn: Any,
    sql: str,
    expected_sqlstate: str,
    *,
    extended: bool,
    stage: str,
) -> dict[str, Any]:
    obs = h.pg_exec_params(conn, sql) if extended else h.pg_exec(conn, sql)
    return _assert_pg_error_clean(h, obs, expected_sqlstate, stage)


def _pg_show_search_path(
    h: CoexistHarness, conn: Any, *, extended: bool, stage: str
) -> tuple[str, dict[str, Any]]:
    obs = _pg_exec_stmt(h, conn, "SHOW search_path", extended=extended, stage=f"{stage}.show_sp")
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{stage}: SHOW search_path status: {obs}")
    h.check(len(obs["fields"]) == 1, f"{stage}: SHOW search_path col count: {obs['fields']}")
    meta = pg_field_meta(obs)[0]
    h.check(meta["name"] == "search_path", f"{stage}: SHOW search_path col name: {meta}")
    h.check(meta["oid"] == OID_TEXT, f"{stage}: SHOW search_path oid expected TEXT(25): {meta}")
    h.check(meta["size"] == -1, f"{stage}: SHOW search_path size expected -1: {meta}")
    h.check(meta["mod"] == -1, f"{stage}: SHOW search_path typmod expected -1: {meta}")
    h.check(meta["format"] == 0, f"{stage}: SHOW search_path format expected 0: {meta}")
    h.check(
        meta["table"] == 0 and meta["attribute"] == 0,
        f"{stage}: SHOW search_path source expected 0/0: {meta}",
    )
    h.check(
        len(obs["rows_text"]) == 1 and len(obs["rows_text"][0]) == 1 and obs["rows_text"][0][0] is not None,
        f"{stage}: SHOW search_path row shape: {obs}",
    )
    val = obs["rows_text"][0][0]
    return val, {
        "value": val,
        "command": obs["command"],
        "row_count": len(obs["rows_text"]),
        "col_count": len(obs["fields"]),
        "field_meta": meta,
    }


def _pg_current_schema(
    h: CoexistHarness, conn: Any, *, extended: bool, stage: str
) -> tuple[str | None, dict[str, Any]]:
    obs = _pg_exec_stmt(
        h, conn, "SELECT current_schema()", extended=extended, stage=f"{stage}.current_schema"
    )
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{stage}: current_schema() status: {obs}")
    h.check(len(obs["fields"]) == 1, f"{stage}: current_schema() col count: {obs['fields']}")
    meta = pg_field_meta(obs)[0]
    h.check(meta["name"] == "current_schema", f"{stage}: current_schema() col name: {meta}")
    h.check(meta["format"] == 0, f"{stage}: current_schema() format expected 0: {meta}")
    h.check(
        meta["table"] == 0 and meta["attribute"] == 0,
        f"{stage}: current_schema() source expected 0/0: {meta}",
    )
    h.check(
        len(obs["rows_text"]) == 1 and len(obs["rows_text"][0]) == 1,
        f"{stage}: current_schema() row shape: {obs}",
    )
    val = obs["rows_text"][0][0]
    return val, {
        "value": val,
        "command": obs["command"],
        "row_count": len(obs["rows_text"]),
        "col_count": len(obs["fields"]),
        "field_meta": meta,
    }


def _pg_probe_unqualified_table(
    h: CoexistHarness,
    conn: Any,
    table_name: str,
    *,
    extended: bool,
    stage: str,
) -> dict[str, Any]:
    sql = f"SELECT id, v FROM {table_name} ORDER BY id"
    obs = _pg_exec_stmt(h, conn, sql, extended=extended, stage=f"{stage}.unqualified_{table_name}")
    h.check(obs["status"] == PGRES_TUPLES_OK, f"{stage}: unqualified {table_name} status: {obs}")
    h.check(
        obs["rows_text"] == [["1", "10"]],
        f"{stage}: unqualified {table_name} rows expected [['1', '10']], got {obs['rows_text']}",
    )
    fields = pg_field_meta(obs)
    h.check(
        [f["name"] for f in fields] == ["id", "v"] and [f["oid"] for f in fields] == [OID_INT4, OID_INT4],
        f"{stage}: unqualified {table_name} fields mismatch: {fields}",
    )
    return {
        "sql": sql,
        "rows_text": obs["rows_text"],
        "command": obs["command"],
        "fields": fields,
    }


def _pg_probe_state(
    h: CoexistHarness,
    conn: Any,
    expected_sp: str,
    expected_cs: str,
    expected_tx: str,
    *,
    extended: bool,
    stage: str,
    check_unqualified_table: str | None = None,
) -> dict[str, Any]:
    tx_before = h.pg_tx_status(conn)
    h.check(
        tx_before == expected_tx,
        f"{stage}: PG tx_status expected {expected_tx!r}, got {tx_before!r}",
    )
    sp, sp_obs = _pg_show_search_path(h, conn, extended=extended, stage=stage)
    h.check(
        sp == expected_sp,
        f"{stage}: SHOW search_path expected {expected_sp!r}, got {sp!r}",
    )
    cs, cs_obs = _pg_current_schema(h, conn, extended=extended, stage=stage)
    h.check(
        cs == expected_cs,
        f"{stage}: current_schema() expected {expected_cs!r}, got {cs!r}",
    )
    out: dict[str, Any] = {
        "tx_status": h.pg_tx_status(conn),
        "show_search_path": sp_obs,
        "current_schema": cs_obs,
    }
    if check_unqualified_table is not None:
        out["unqualified_read"] = _pg_probe_unqualified_table(
            h, conn, check_unqualified_table, extended=extended, stage=stage
        )
    h.check(
        h.pg_tx_status(conn) == expected_tx,
        f"{stage}: PG tx_status changed unexpectedly after probes: {h.pg_tx_status(conn)!r}",
    )
    return out


def _mysql_get_sql_mode(
    h: CoexistHarness, client: MysqlWireClient, stage: str
) -> tuple[str, dict[str, Any]]:
    res = h.mysql_ok(client, "SELECT @@SESSION.sql_mode")
    h.check(res["warnings"] == 0, f"{stage}: unexpected MySQL warnings on @@SESSION.sql_mode: {res}")
    h.check(
        len(res["rows"]) == 1 and len(res["rows"][0]) == 1 and res["rows"][0][0] is not None,
        f"{stage}: @@SESSION.sql_mode shape: {res}",
    )
    val = res["rows"][0][0]
    return val, {
        "value": val,
        "warnings": res["warnings"],
        "status_flags": res["status_flags"],
        "columns": mysql_col_meta(res),
    }


def _mysql_probe_ansi_quotes(
    h: CoexistHarness,
    client: MysqlWireClient,
    db_name: str,
    expected_mode: str,
    expected_quote_val: str,
    stage: str,
    *,
    include_prepared: bool = False,
) -> dict[str, Any]:
    mode, mode_obs = _mysql_get_sql_mode(h, client, stage)
    h.check(
        mode == expected_mode,
        f"{stage}: MySQL @@SESSION.sql_mode expected {expected_mode!r}, got {mode!r}",
    )
    # Distinguishable quote-parsing query:
    # - Without ANSI_QUOTES: "v" is a string literal -> returns 'v'
    # - With ANSI_QUOTES:    "v" is column identifier v -> returns '10'
    quote_sql = f'SELECT "v" FROM `{db_name}`.`t` WHERE id = 1'
    q_res = h.mysql_ok(client, quote_sql)
    h.check(q_res["warnings"] == 0, f"{stage}: unexpected MySQL warnings on quote probe: {q_res}")
    h.check(
        q_res["rows"] == [[expected_quote_val]],
        f"{stage}: MySQL quote probe ({quote_sql}) under sql_mode={expected_mode!r} "
        f"expected [[{expected_quote_val!r}]], got {q_res['rows']!r}",
    )
    q_cols = mysql_col_meta(q_res)
    h.check(len(q_cols) == 1, f"{stage}: MySQL quote probe col count: {q_cols}")
    if "ANSI_QUOTES" in expected_mode.split(","):
        h.check(
            q_cols[0]["type_code"] == MYSQL_TYPE_LONG
            and q_cols[0]["table"] == "t"
            and q_cols[0]["name"] == "v",
            f"{stage}: ANSI_QUOTES should resolve \"v\" to column t.v (INT/LONG): {q_cols[0]}",
        )
    else:
        h.check(
            q_cols[0]["table"] == "" and q_cols[0]["org_table"] == "",
            f"{stage}: without ANSI_QUOTES, \"v\" should be string literal (empty table): {q_cols[0]}",
        )

    out: dict[str, Any] = {
        "sql_mode": mode_obs,
        "quote_query": {
            "sql": quote_sql,
            "rows": q_res["rows"],
            "warnings": q_res["warnings"],
            "status_flags": q_res["status_flags"],
            "column_meta": q_cols[0],
        },
    }

    if include_prepared:
        prep_sql = f'SELECT "v" FROM `{db_name}`.`t` WHERE id = ?'
        prep = client.stmt_prepare(prep_sql)
        h.check(
            bool(prep["ok"]) and prep["num_params"] == 1 and prep["num_columns"] == 1,
            f"{stage}: MySQL stmt_prepare quote probe failed: {prep}",
        )
        stmt_id = prep["stmt_id"]
        try:
            exec_res = client.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
            h.check(
                bool(exec_res["ok"])
                and exec_res["warnings"] == 0
                and exec_res["rows"] == [[expected_quote_val]],
                f"{stage}: MySQL prepared quote probe expected [[{expected_quote_val!r}]], got {exec_res}",
            )
            p_cols = mysql_col_meta(exec_res)
            out["quote_prepared"] = {
                "sql": prep_sql,
                "stmt_id": stmt_id,
                "rows": exec_res["rows"],
                "warnings": exec_res["warnings"],
                "status_flags": exec_res["status_flags"],
                "column_meta": p_cols[0],
            }
        finally:
            client.stmt_close(stmt_id)

    return out


def _assert_fixture_rows(
    h: CoexistHarness,
    pg_conn: Any,
    mysql_conn: MysqlWireClient,
    stage: str,
) -> dict[str, Any]:
    pg_d = h.pg_read_ordered_rows(pg_conn, "public.t")
    h.check(pg_d["rows_text"] == [["1", "10"]], f"{stage}: PG public.t mismatch: {pg_d}")
    my_d = h.mysql_read_ordered_rows(mysql_conn, h.db_d, "t")
    h.check(my_d["rows"] == [["1", "10"]], f"{stage}: MySQL D.t mismatch: {my_d}")
    my_e = h.mysql_read_ordered_rows(mysql_conn, h.db_e, "t")
    h.check(my_e["rows"] == [["1", "90"]], f"{stage}: MySQL E.t sentinel mismatch: {my_e}")
    return {"pg_d": pg_d, "mysql_d": my_d, "mysql_e": my_e}


def _verify_identity_and_mapping(
    h: CoexistHarness,
    pg_a: Any,
    pg_b: Any,
    mysql_m: MysqlWireClient,
    mysql_m2: MysqlWireClient,
) -> dict[str, Any]:
    pg_a_ctx = h.capture_pg_session_context(pg_a)
    pg_b_ctx = h.capture_pg_session_context(pg_b)
    my_m_ctx = h.capture_mysql_session_context(mysql_m)
    my_m2_ctx = h.capture_mysql_session_context(mysql_m2)

    for lbl, ctx in (("pg_a", pg_a_ctx), ("pg_b", pg_b_ctx)):
        h.check(ctx["db"] == h.db_d, f"{lbl}: db mismatch: {ctx}")
        h.check(ctx["current_database"] == h.db_d, f"{lbl}: current_database mismatch: {ctx}")
        h.check(ctx["current_schema"] == "public", f"{lbl}: current_schema mismatch: {ctx}")
        h.check(ctx["transaction_isolation"] == "read committed", f"{lbl}: isolation mismatch: {ctx}")
        h.check(ctx["tx_status"] == "I", f"{lbl}: initial tx_status expected I: {ctx}")
    h.check(
        pg_a_ctx["backend_pid"] != pg_b_ctx["backend_pid"],
        f"PG A and B must be distinct physical sessions: A={pg_a_ctx['backend_pid']} B={pg_b_ctx['backend_pid']}",
    )
    for lbl, ctx in (("mysql_m", my_m_ctx), ("mysql_m2", my_m2_ctx)):
        h.check(ctx["database"] == h.db_d, f"{lbl}: database mismatch: {ctx}")
        h.check(ctx["transaction_isolation"] == "READ-COMMITTED", f"{lbl}: isolation mismatch: {ctx}")
        h.check(ctx["autocommit"] == "1", f"{lbl}: autocommit mismatch: {ctx}")
    h.check(
        my_m_ctx["connection_id"] != my_m2_ctx["connection_id"],
        f"MySQL M and M2 must be distinct physical sessions: M={my_m_ctx['connection_id']} M2={my_m2_ctx['connection_id']}",
    )

    my_cat = h.mysql_ok(
        mysql_m,
        "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
        f"WHERE TABLE_SCHEMA IN ('{h.db_d}', '{h.db_e}') AND TABLE_NAME = 't' "
        "ORDER BY TABLE_SCHEMA, TABLE_NAME",
    )
    h.check(
        my_cat["rows"] == sorted([[h.db_d, "t"], [h.db_e, "t"]]),
        f"catalog mapping mismatch: {my_cat}",
    )

    # Bidirectional mapping check: update via MySQL D.t -> observe on PG public.t -> restore via PG -> observe on MySQL D.t
    # while E.t sentinel remains untouched at (1, 90).
    h.mysql_ok(mysql_m, f"UPDATE `{h.db_d}`.`t` SET v = 11 WHERE id = 1")
    pg_mid = h.pg_read_ordered_rows(pg_a, "public.t")
    e_mid = h.mysql_read_ordered_rows(mysql_m, h.db_e, "t")
    h.check(pg_mid["rows_text"] == [["1", "11"]], f"bidirectional mapping MySQL->PG failed: {pg_mid}")
    h.check(e_mid["rows"] == [["1", "90"]], f"sentinel E.t disturbed during mapping check: {e_mid}")

    upd_back = h.pg_exec_ok(pg_a, "UPDATE public.t SET v = 10 WHERE id = 1")
    h.check(upd_back["cmd_tuples"] == "1", f"PG restore UPDATE cmd_tuples: {upd_back}")
    init_rows = _assert_fixture_rows(h, pg_b, mysql_m, "identity_mapping_restored")

    return {
        "server_pid": h.server_pid,
        "pg_port": h.pg_port,
        "mysql_port": h.mysql_port,
        "db_d": h.db_d,
        "db_e": h.db_e,
        "pg_a": pg_a_ctx,
        "pg_b": pg_b_ctx,
        "mysql_m": my_m_ctx,
        "mysql_m2": my_m2_ctx,
        "catalog_rows": my_cat["rows"],
        "bidirectional_verified": True,
        "fixture_rows": init_rows,
    }


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay SET SESSION search_path COMMIT/ROLLBACK/error-ROLLBACK/RESET on real PG reference
    with two independent connections and a unique dedicated probe table in public."""
    pg_ref_a = h.open_pg_reference()
    if pg_ref_a is None:
        return None, False
    pg_ref_b = h.open_pg_reference_extra()
    h.check(pg_ref_b is not None, "PG reference second connection failed")

    tbl = f"pg20_ref_t11_{h.server_pid}_{h.pg_port}"
    orig_sp_a = ""
    orig_sp_b = ""
    created = False
    try:
        orig_sp_a = h.pg_exec_ok(pg_ref_a, "SHOW search_path")["rows_text"][0][0]
        orig_sp_b = h.pg_exec_ok(pg_ref_b, "SHOW search_path")["rows_text"][0][0]

        h.pg_exec_ok(pg_ref_a, f"DROP TABLE IF EXISTS public.{tbl}")
        h.pg_exec_ok(pg_ref_a, f"CREATE TABLE public.{tbl} (id INT PRIMARY KEY, v INT)")
        created = True
        h.pg_exec_ok(pg_ref_a, f"INSERT INTO public.{tbl} VALUES (1, 10)")

        h.pg_exec_ok(pg_ref_a, "SET SESSION search_path TO public")
        h.pg_exec_ok(pg_ref_b, "SET SESSION search_path TO public")
        base_a = _pg_probe_state(
            h, pg_ref_a, "public", "public", "I", extended=False, stage="pg_ref.base", check_unqualified_table=tbl
        )
        base_b = _pg_probe_state(
            h, pg_ref_b, "public", "public", "I", extended=False, stage="pg_ref.base_b", check_unqualified_table=tbl
        )

        # 1) COMMIT persists search_path & current_schema() changes to pg_catalog while t still resolves
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        h.pg_exec_ok(pg_ref_a, "SET SESSION search_path TO pg_catalog, public")
        in_commit = _pg_probe_state(
            h, pg_ref_a, "pg_catalog, public", "pg_catalog", "T", extended=False, stage="pg_ref.in_commit", check_unqualified_table=tbl
        )
        _pg_probe_state(
            h, pg_ref_b, "public", "public", "I", extended=False, stage="pg_ref.b_during_commit", check_unqualified_table=tbl
        )
        h.pg_exec_ok(pg_ref_a, "COMMIT")
        after_commit = _pg_probe_state(
            h, pg_ref_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage="pg_ref.after_commit", check_unqualified_table=tbl
        )

        # 2) ROLLBACK restores pre-BEGIN search_path AND current_schema()
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        h.pg_exec_ok(pg_ref_a, "SET SESSION search_path TO public")
        in_rb_pub = _pg_probe_state(
            h, pg_ref_a, "public", "public", "T", extended=False, stage="pg_ref.in_rb_pub", check_unqualified_table=tbl
        )
        h.pg_exec_ok(pg_ref_a, "ROLLBACK")
        after_rb_pub = _pg_probe_state(
            h, pg_ref_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage="pg_ref.after_rb_pub", check_unqualified_table=tbl
        )

        # 3) Failed tx (42601) -> E -> 25P02 -> ROLLBACK restores pre-BEGIN search_path
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        h.pg_exec_ok(pg_ref_a, "SET SESSION search_path TO pg_catalog")
        in_err_pre = _pg_probe_state(
            h, pg_ref_a, "pg_catalog", "pg_catalog", "T", extended=False, stage="pg_ref.in_err_pre"
        )
        err_42601 = _pg_exec_expect_err(
            h, pg_ref_a, "SET SESSION search_path TO NULL", "42601", extended=False, stage="pg_ref.err_42601"
        )
        h.check(h.pg_tx_status(pg_ref_a) == "E", "pg_ref: expected tx E after 42601")
        err_25p02 = _pg_exec_expect_err(
            h, pg_ref_a, "SHOW search_path", "25P02", extended=False, stage="pg_ref.err_25p02"
        )
        h.pg_exec_ok(pg_ref_a, "ROLLBACK")
        after_err_rb = _pg_probe_state(
            h, pg_ref_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage="pg_ref.after_err_rb", check_unqualified_table=tbl
        )

        # 4) Failed tx via unqualified table lookup (42P01) when search_path = 'pg_catalog'
        h.pg_exec_ok(pg_ref_a, "BEGIN")
        h.pg_exec_ok(pg_ref_a, "SET SESSION search_path TO pg_catalog")
        err_42p01 = _pg_exec_expect_err(
            h, pg_ref_a, f"SELECT id, v FROM {tbl} ORDER BY id", "42P01", extended=False, stage="pg_ref.err_42p01"
        )
        h.check(h.pg_tx_status(pg_ref_a) == "E", "pg_ref: expected tx E after 42P01")
        h.pg_exec_ok(pg_ref_a, "ROLLBACK")
        after_42p01_rb = _pg_probe_state(
            h, pg_ref_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage="pg_ref.after_42p01_rb", check_unqualified_table=tbl
        )

        # 5) RESET search_path
        h.pg_exec_ok(pg_ref_a, "RESET search_path")
        after_reset = h.pg_exec_ok(pg_ref_a, "SHOW search_path")["rows_text"][0][0]

        exact_pg = h.mark_pg_reference_replayed("t11_pg_reference_replay")
        results = {
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "exact_target_180006": exact_pg,
            "probe_table": tbl,
            "baseline_a": base_a,
            "baseline_b": base_b,
            "in_commit": in_commit,
            "after_commit": after_commit,
            "in_rb_pub": in_rb_pub,
            "after_rb_pub": after_rb_pub,
            "in_err_pre": in_err_pre,
            "err_42601": err_42601,
            "err_25p02": err_25p02,
            "after_err_rb": after_err_rb,
            "err_42p01": err_42p01,
            "after_42p01_rb": after_42p01_rb,
            "after_reset": after_reset,
        }
        h.record_stage("t11_reference", "pg_dual_conn_replay", "pg", results, capability=CAPABILITY)
        return results, exact_pg
    finally:
        for conn, orig in ((pg_ref_a, orig_sp_a), (pg_ref_b, orig_sp_b)):
            if conn is not None:
                try:
                    if h.pg_tx_status(conn) in ("T", "E"):
                        h.pg_exec(conn, "ROLLBACK")
                    if orig:
                        h.pg_exec(conn, f"SET SESSION search_path TO {orig}")
                    else:
                        h.pg_exec(conn, "RESET search_path")
                except Exception as err:
                    h.cleanup_errors.append(f"t11_pg_ref_reset: {err}")
        if created:
            try:
                h.pg_exec_ok(pg_ref_a, f"DROP TABLE IF EXISTS public.{tbl}")
                chk = h.pg_exec_ok(
                    pg_ref_a,
                    "SELECT table_name FROM information_schema.tables "
                    f"WHERE table_schema = 'public' AND table_name = '{tbl}'",
                )
                if chk["rows_text"]:
                    h.cleanup_errors.append(f"pg_ref table still exists: public.{tbl}")
            except Exception as err:
                h.cleanup_errors.append(f"pg_ref drop table failed: {err}")
        if pg_ref_b is not None:
            h.close_pg(pg_ref_b)
        h.close_pg(pg_ref_a)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay SET SESSION sql_mode (`ANSI_QUOTES`, `''`, `HIGH_NOT_PRECEDENCE`, invalid 1231/42000)
    on real MySQL 8 reference with two independent connections and a dedicated database."""
    my_ref_a = h.open_mysql_reference()
    if my_ref_a is None:
        return None
    my_ref_b = h.open_mysql_reference_extra()
    h.check(my_ref_b is not None, "MySQL reference second connection failed")

    ref_db = f"pg20_ref_t11_{h.server_pid}_{h.mysql_port}"
    orig_a = ""
    orig_b = ""
    created = False
    try:
        orig_a = h.mysql_ok(my_ref_a, "SELECT @@SESSION.sql_mode")["rows"][0][0]
        orig_b = h.mysql_ok(my_ref_b, "SELECT @@SESSION.sql_mode")["rows"][0][0]

        h.mysql_ok(my_ref_a, f"CREATE DATABASE `{ref_db}`")
        created = True
        h.mysql_ok(my_ref_a, f"CREATE TABLE `{ref_db}`.`t` (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref_a, f"INSERT INTO `{ref_db}`.`t` VALUES (1, 10)")

        h.mysql_ok(my_ref_a, "SET SESSION sql_mode = ''")
        h.mysql_ok(my_ref_b, "SET SESSION sql_mode = ''")
        base_a = _mysql_probe_ansi_quotes(
            h, my_ref_a, ref_db, "", "v", "my_ref.base_a", include_prepared=True
        )
        base_b = _mysql_probe_ansi_quotes(h, my_ref_b, ref_db, "", "v", "my_ref.base_b")

        # 1) COMMIT persists ANSI_QUOTES + quote parsing switches from literal 'v' to column 10
        h.mysql_ok(my_ref_a, "BEGIN")
        h.mysql_ok(my_ref_a, "SET SESSION sql_mode = 'ANSI_QUOTES'")
        in_commit = _mysql_probe_ansi_quotes(
            h, my_ref_a, ref_db, "ANSI_QUOTES", "10", "my_ref.in_commit", include_prepared=True
        )
        _mysql_probe_ansi_quotes(h, my_ref_b, ref_db, "", "v", "my_ref.b_in_commit")
        h.mysql_ok(my_ref_a, "COMMIT")
        after_commit = _mysql_probe_ansi_quotes(
            h, my_ref_a, ref_db, "ANSI_QUOTES", "10", "my_ref.after_commit", include_prepared=True
        )

        # 2) ROLLBACK STILL persists sql_mode = '' (MySQL native semantics)
        h.mysql_ok(my_ref_a, "BEGIN")
        h.mysql_ok(my_ref_a, "SET SESSION sql_mode = ''")
        in_rb_empty = _mysql_probe_ansi_quotes(
            h, my_ref_a, ref_db, "", "v", "my_ref.in_rb_empty"
        )
        h.mysql_ok(my_ref_a, "ROLLBACK")
        after_rb_empty = _mysql_probe_ansi_quotes(
            h, my_ref_a, ref_db, "", "v", "my_ref.after_rb_empty", include_prepared=True
        )

        # 3) ROLLBACK STILL persists sql_mode = 'ANSI_QUOTES' (both setting and quote parsing!)
        h.mysql_ok(my_ref_a, "BEGIN")
        h.mysql_ok(my_ref_a, "SET SESSION sql_mode = 'ANSI_QUOTES'")
        in_rb_ansi = _mysql_probe_ansi_quotes(
            h, my_ref_a, ref_db, "ANSI_QUOTES", "10", "my_ref.in_rb_ansi"
        )
        h.mysql_ok(my_ref_a, "ROLLBACK")
        after_rb_ansi = _mysql_probe_ansi_quotes(
            h, my_ref_a, ref_db, "ANSI_QUOTES", "10", "my_ref.after_rb_ansi", include_prepared=True
        )

        # 4) ROLLBACK STILL persists HIGH_NOT_PRECEDENCE
        h.mysql_ok(my_ref_a, "BEGIN")
        h.mysql_ok(my_ref_a, "SET SESSION sql_mode = 'HIGH_NOT_PRECEDENCE'")
        h.mysql_ok(my_ref_a, "ROLLBACK")
        after_rb_hnp = _mysql_probe_ansi_quotes(
            h, my_ref_a, ref_db, "HIGH_NOT_PRECEDENCE", "v", "my_ref.after_rb_hnp"
        )

        # 5) Invalid sql_mode returns 1231 / 42000 and retains HIGH_NOT_PRECEDENCE
        bad_raw = my_ref_a.query("SET SESSION sql_mode = 'PG20_NONEXISTENT_SQL_MODE'")
        bad_err = _assert_mysql_error_clean(h, bad_raw, 1231, "42000", "my_ref.invalid_sql_mode")
        retained_after_err = _mysql_probe_ansi_quotes(
            h, my_ref_a, ref_db, "HIGH_NOT_PRECEDENCE", "v", "my_ref.after_err"
        )

        h.mark_mysql_reference_replayed("t11_mysql_reference_replay")
        results = {
            "database": ref_db,
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "baseline_a": base_a,
            "baseline_b": base_b,
            "in_commit": in_commit,
            "after_commit": after_commit,
            "in_rb_empty": in_rb_empty,
            "after_rb_empty": after_rb_empty,
            "in_rb_ansi": in_rb_ansi,
            "after_rb_ansi": after_rb_ansi,
            "after_rb_hnp": after_rb_hnp,
            "invalid_sql_mode": bad_err,
            "retained_after_err": retained_after_err,
        }
        h.record_stage(
            "t11_reference", "mysql_dual_conn_replay", "mysql", results, capability=CAPABILITY
        )
        return results
    finally:
        for conn, orig in ((my_ref_a, orig_a), (my_ref_b, orig_b)):
            if conn is not None:
                try:
                    conn.query("ROLLBACK")
                    escaped = orig.replace("'", "''")
                    conn.query(f"SET SESSION sql_mode = '{escaped}'")
                except Exception as err:
                    h.cleanup_errors.append(f"t11_my_ref_reset: {err}")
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
                h.cleanup_errors.append(f"mysql_ref drop db failed: {err}")
        if my_ref_b is not None:
            h.close_mysql(my_ref_b)
        h.close_mysql(my_ref_a)


def _compare_pg_with_ref(
    h: CoexistHarness,
    label: str,
    pg_ref: dict[str, Any] | None,
    *,
    local_after_commit: dict[str, Any],
    local_after_rb: dict[str, Any],
    local_err_42601: dict[str, Any],
    local_err_25p02: dict[str, Any],
    local_err_42p01: dict[str, Any] | None = None,
) -> dict[str, Any]:
    if pg_ref is None:
        return {"compared": False, "reason": "pg_reference_missing"}

    h.check(
        local_after_commit["show_search_path"]["value"] == pg_ref["after_commit"]["show_search_path"]["value"],
        f"PG ref after_commit search_path mismatch ({label})",
    )
    h.check(
        local_after_commit["current_schema"]["value"] == pg_ref["after_commit"]["current_schema"]["value"],
        f"PG ref after_commit current_schema mismatch ({label})",
    )
    h.check(
        local_after_rb["show_search_path"]["value"] == pg_ref["after_rb_pub"]["show_search_path"]["value"],
        f"PG ref after_rb search_path mismatch ({label})",
    )
    h.check(
        local_after_rb["current_schema"]["value"] == pg_ref["after_rb_pub"]["current_schema"]["value"],
        f"PG ref after_rb current_schema mismatch ({label})",
    )
    h.check(
        local_err_42601["sqlstate"] == pg_ref["err_42601"]["sqlstate"],
        f"PG ref 42601 SQLSTATE mismatch ({label})",
    )
    h.check(
        local_err_25p02["sqlstate"] == pg_ref["err_25p02"]["sqlstate"],
        f"PG ref 25P02 SQLSTATE mismatch ({label})",
    )
    if local_err_42p01 is not None:
        h.check(
            local_err_42p01["sqlstate"] == pg_ref["err_42p01"]["sqlstate"],
            f"PG ref 42P01 SQLSTATE mismatch ({label})",
        )

    loc_sp_f = local_after_commit["show_search_path"]["field_meta"]
    ref_sp_f = pg_ref["after_commit"]["show_search_path"]["field_meta"]
    for k in ("name", "oid", "size", "mod", "format", "table", "attribute"):
        h.check(
            loc_sp_f[k] == ref_sp_f[k],
            f"PG ref SHOW search_path field '{k}' mismatch ({label}): local={loc_sp_f} ref={ref_sp_f}",
        )

    loc_cs_f = local_after_commit["current_schema"]["field_meta"]
    ref_cs_f = pg_ref["after_commit"]["current_schema"]["field_meta"]
    cs_deltas = {
        k: {"local": loc_cs_f[k], "ref": ref_cs_f[k]}
        for k in ("name", "oid", "size", "mod", "format", "table", "attribute")
        if loc_cs_f[k] != ref_cs_f[k]
    }
    h.check(
        loc_cs_f["name"] == ref_cs_f["name"] and loc_cs_f["format"] == ref_cs_f["format"],
        f"PG ref current_schema() name/format mismatch ({label}): local={loc_cs_f} ref={ref_cs_f}",
    )

    return {
        "compared": True,
        "server_version_num": pg_ref["server_version_num"],
        "exact_target_180006": pg_ref["exact_target_180006"],
        "show_search_path_exact_field_match": loc_sp_f == ref_sp_f,
        "current_schema_field_deltas": cs_deltas,
        "sqlstates_match": True,
    }


def _compare_mysql_with_ref(
    h: CoexistHarness,
    label: str,
    my_ref: dict[str, Any] | None,
    *,
    local_after_commit: dict[str, Any],
    local_after_rb_empty: dict[str, Any],
    local_after_rb_ansi: dict[str, Any],
    local_invalid: dict[str, Any],
) -> dict[str, Any]:
    if my_ref is None:
        return {"compared": False, "reason": "mysql_reference_missing"}

    h.check(
        local_after_commit["sql_mode"]["value"] == my_ref["after_commit"]["sql_mode"]["value"],
        f"MySQL ref after_commit sql_mode mismatch ({label})",
    )
    h.check(
        local_after_commit["quote_query"]["rows"] == my_ref["after_commit"]["quote_query"]["rows"],
        f"MySQL ref after_commit quote_query rows mismatch ({label})",
    )
    h.check(
        local_after_rb_empty["sql_mode"]["value"] == my_ref["after_rb_empty"]["sql_mode"]["value"],
        f"MySQL ref after_rb_empty sql_mode mismatch ({label})",
    )
    h.check(
        local_after_rb_empty["quote_query"]["rows"] == my_ref["after_rb_empty"]["quote_query"]["rows"],
        f"MySQL ref after_rb_empty quote_query rows mismatch ({label})",
    )
    h.check(
        local_after_rb_ansi["sql_mode"]["value"] == my_ref["after_rb_ansi"]["sql_mode"]["value"],
        f"MySQL ref after_rb_ansi sql_mode mismatch ({label})",
    )
    h.check(
        local_after_rb_ansi["quote_query"]["rows"] == my_ref["after_rb_ansi"]["quote_query"]["rows"],
        f"MySQL ref after_rb_ansi quote_query rows mismatch ({label})",
    )
    if "quote_prepared" in local_after_commit and "quote_prepared" in my_ref["after_commit"]:
        h.check(
            local_after_commit["quote_prepared"]["rows"] == my_ref["after_commit"]["quote_prepared"]["rows"],
            f"MySQL ref prepared quote rows mismatch ({label})",
        )
    h.check(
        local_invalid["error_code"] == my_ref["invalid_sql_mode"]["error_code"]
        and local_invalid["sqlstate"] == my_ref["invalid_sql_mode"]["sqlstate"],
        f"MySQL ref invalid sql_mode error mismatch ({label})",
    )

    loc_c = local_after_commit["quote_query"]["column_meta"]
    ref_c = my_ref["after_commit"]["quote_query"]["column_meta"]
    for k in ("catalog", "table", "org_table", "name", "org_name", "type_code", "charset", "decimals"):
        h.check(
            loc_c[k] == ref_c[k],
            f"MySQL ref ANSI_QUOTES col '{k}' mismatch ({label}): local={loc_c} ref={ref_c}",
        )
    col_deltas = {
        k: {"local": loc_c[k], "ref": ref_c[k]}
        for k in ("length", "flags")
        if loc_c[k] != ref_c[k]
    }
    return {
        "compared": True,
        "version": my_ref["version"],
        "values_and_errors_match": True,
        "ansi_quotes_col_core_match": True,
        "ansi_quotes_col_deltas": col_deltas,
    }


def _run_pg_lifecycle_sequence(
    h: CoexistHarness,
    pg_a: Any,
    pg_b: Any,
    mysql_m: MysqlWireClient,
    mode_label: str,
    extended: bool,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    path_tag = "extended" if extended else "simple"
    case_id = f"t11_pg_set_session_{mode_label}_{path_tag}"

    h.mysql_ok(mysql_m, "SET SESSION sql_mode = ''")
    expected_m_mode = ""

    # Establish clean baseline on PG A and peer PG B
    _pg_exec_stmt(h, pg_a, "SET SESSION search_path TO public", extended=extended, stage=f"{case_id}.set_base_a")
    _pg_exec_stmt(h, pg_b, "SET SESSION search_path TO public", extended=False, stage=f"{case_id}.set_base_b")
    base_a = _pg_probe_state(
        h, pg_a, "public", "public", "I", extended=extended, stage=f"{case_id}.base_a", check_unqualified_table="t"
    )
    base_b = _pg_probe_state(
        h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.base_b", check_unqualified_table="t"
    )
    base_m = _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, expected_m_mode, "v", f"{case_id}.base_m")
    h.record_stage(case_id, "baseline", "dual", {"pg_a": base_a, "pg_b": base_b, "mysql_m": base_m}, capability=CAPABILITY)

    # Extended path also verifies PQprepare / PQdescribePrepared / PQexecPrepared for current_schema()
    prep_obs: dict[str, Any] | None = None
    prep_name = f"t11_cs_{mode_label.replace('.', '_')}"
    if extended:
        prep = h.pg_prepare(pg_a, prep_name, "SELECT current_schema()")
        h.check(prep["status"] == PGRES_COMMAND_OK, f"{case_id}: pg_prepare failed: {prep}")
        desc = h.pg_describe_prepared(pg_a, prep_name)
        h.check(desc["status"] == PGRES_COMMAND_OK and len(desc["fields"]) == 1, f"{case_id}: pg_describe failed: {desc}")
        prep_exec = h.pg_exec_prepared(pg_a, prep_name)
        h.check(
            prep_exec["status"] == PGRES_TUPLES_OK and prep_exec["rows_text"] == [["public"]],
            f"{case_id}: pg_exec_prepared baseline mismatch: {prep_exec}",
        )
        prep_obs = {"stmt": prep_name, "describe_field": pg_field_meta(desc)[0], "baseline": prep_exec["rows_text"]}

    try:
        # 1) COMMIT persists SET SESSION search_path (both SHOW and current_schema() behavior)
        _pg_exec_stmt(h, pg_a, "BEGIN", extended=extended, stage=f"{case_id}.commit_begin")
        _pg_exec_stmt(
            h, pg_a, "SET SESSION search_path TO pg_catalog, public", extended=extended, stage=f"{case_id}.commit_set"
        )
        in_commit_a = _pg_probe_state(
            h, pg_a, "pg_catalog, public", "pg_catalog", "T", extended=extended, stage=f"{case_id}.in_commit_a", check_unqualified_table="t"
        )
        if extended:
            p_in = h.pg_exec_prepared(pg_a, prep_name)
            h.check(p_in["rows_text"] == [["pg_catalog"]], f"{case_id}: prepared in_commit mismatch: {p_in}")
        in_commit_b = _pg_probe_state(
            h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.in_commit_b", check_unqualified_table="t"
        )
        in_commit_m = _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, expected_m_mode, "v", f"{case_id}.in_commit_m")
        in_commit_rows = _assert_fixture_rows(h, pg_b, mysql_m, f"{case_id}.in_commit_rows")
        h.record_stage(
            case_id,
            "in_commit_tx",
            "dual",
            {"pg_a": in_commit_a, "pg_b": in_commit_b, "mysql_m": in_commit_m, "rows": in_commit_rows},
            capability=CAPABILITY,
        )

        _pg_exec_stmt(h, pg_a, "COMMIT", extended=extended, stage=f"{case_id}.commit_end")
        after_commit_a = _pg_probe_state(
            h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=extended, stage=f"{case_id}.after_commit_a", check_unqualified_table="t"
        )
        if extended:
            p_ac = h.pg_exec_prepared(pg_a, prep_name)
            h.check(p_ac["rows_text"] == [["pg_catalog"]], f"{case_id}: prepared after_commit mismatch: {p_ac}")
        _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.after_commit_b")
        _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, expected_m_mode, "v", f"{case_id}.after_commit_m")
        h.record_stage(case_id, "after_commit", "pg", after_commit_a, capability=CAPABILITY)

        # 2) ROLLBACK restores pre-BEGIN search_path AND current_schema() (from 'public' back to 'pg_catalog, public')
        _pg_exec_stmt(h, pg_a, "BEGIN", extended=extended, stage=f"{case_id}.rb_pub_begin")
        _pg_exec_stmt(h, pg_a, "SET SESSION search_path TO public", extended=extended, stage=f"{case_id}.rb_pub_set")
        in_rb_pub_a = _pg_probe_state(
            h, pg_a, "public", "public", "T", extended=extended, stage=f"{case_id}.in_rb_pub_a", check_unqualified_table="t"
        )
        if extended:
            p_rb_in = h.pg_exec_prepared(pg_a, prep_name)
            h.check(p_rb_in["rows_text"] == [["public"]], f"{case_id}: prepared in_rb_pub mismatch: {p_rb_in}")
        _pg_exec_stmt(h, pg_a, "ROLLBACK", extended=extended, stage=f"{case_id}.rb_pub_end")
        after_rb_pub_a = _pg_probe_state(
            h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=extended, stage=f"{case_id}.after_rb_pub_a", check_unqualified_table="t"
        )
        if extended:
            p_rb_out = h.pg_exec_prepared(pg_a, prep_name)
            h.check(p_rb_out["rows_text"] == [["pg_catalog"]], f"{case_id}: prepared after_rb_pub mismatch: {p_rb_out}")
        h.record_stage(
            case_id,
            "rollback_restores_pre_begin_and_current_schema",
            "pg",
            {"in_tx": in_rb_pub_a, "after_rollback": after_rb_pub_a},
            capability=CAPABILITY,
        )

        # 3) ROLLBACK from 'pg_catalog' restores 'pg_catalog, public' (retaining original variant)
        _pg_exec_stmt(h, pg_a, "BEGIN", extended=extended, stage=f"{case_id}.rb_cat_begin")
        _pg_exec_stmt(h, pg_a, "SET SESSION search_path TO pg_catalog", extended=extended, stage=f"{case_id}.rb_cat_set")
        in_rb_cat_a = _pg_probe_state(
            h, pg_a, "pg_catalog", "pg_catalog", "T", extended=extended, stage=f"{case_id}.in_rb_cat_a"
        )
        _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.in_rb_cat_b")
        _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, expected_m_mode, "v", f"{case_id}.in_rb_cat_m")
        _assert_fixture_rows(h, pg_b, mysql_m, f"{case_id}.in_rb_cat_rows")
        _pg_exec_stmt(h, pg_a, "ROLLBACK", extended=extended, stage=f"{case_id}.rb_cat_end")
        after_rb_cat_a = _pg_probe_state(
            h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=extended, stage=f"{case_id}.after_rb_cat_a", check_unqualified_table="t"
        )
        h.record_stage(
            case_id,
            "rollback_from_pg_catalog",
            "pg",
            {"in_tx": in_rb_cat_a, "after_rollback": after_rb_cat_a},
            capability=CAPABILITY,
        )

        # 4) Failed transaction (42601 via SET SESSION search_path TO NULL) -> E -> 25P02 -> ROLLBACK
        _pg_exec_stmt(h, pg_a, "BEGIN", extended=extended, stage=f"{case_id}.err42601_begin")
        _pg_exec_stmt(h, pg_a, "SET SESSION search_path TO pg_catalog", extended=extended, stage=f"{case_id}.err42601_set")
        _pg_probe_state(h, pg_a, "pg_catalog", "pg_catalog", "T", extended=extended, stage=f"{case_id}.err42601_pre")
        err_42601 = _pg_exec_expect_err(
            h, pg_a, "SET SESSION search_path TO NULL", "42601", extended=extended, stage=f"{case_id}.err42601"
        )
        h.check(h.pg_tx_status(pg_a) == "E", f"{case_id}: expected tx E after 42601")
        err_25p02 = _pg_exec_expect_err(
            h, pg_a, "SHOW search_path", "25P02", extended=extended, stage=f"{case_id}.err25p02"
        )
        h.check(h.pg_tx_status(pg_a) == "E", f"{case_id}: expected tx E after 25P02")
        _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.err42601_b")
        _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, expected_m_mode, "v", f"{case_id}.err42601_m")
        _assert_fixture_rows(h, pg_b, mysql_m, f"{case_id}.err42601_rows")
        _pg_exec_stmt(h, pg_a, "ROLLBACK", extended=extended, stage=f"{case_id}.err42601_rb")
        after_err42601_rb = _pg_probe_state(
            h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=extended, stage=f"{case_id}.after_err42601_rb", check_unqualified_table="t"
        )
        h.record_stage(
            case_id,
            "failed_tx_42601_rollback",
            "dual",
            {"first_error": err_42601, "aborted_error": err_25p02, "after_rollback": after_err42601_rb},
            capability=CAPABILITY,
        )

        # 5) Failed transaction via real name resolution (42P01 when search_path = 'pg_catalog' hides public.t)
        _pg_exec_stmt(h, pg_a, "BEGIN", extended=extended, stage=f"{case_id}.err42p01_begin")
        _pg_exec_stmt(h, pg_a, "SET SESSION search_path TO pg_catalog", extended=extended, stage=f"{case_id}.err42p01_set")
        err_42p01 = _pg_exec_expect_err(
            h, pg_a, "SELECT id, v FROM t ORDER BY id", "42P01", extended=extended, stage=f"{case_id}.err42p01"
        )
        h.check(h.pg_tx_status(pg_a) == "E", f"{case_id}: expected tx E after 42P01")
        err_25p02_b = _pg_exec_expect_err(
            h, pg_a, "SELECT current_schema()", "25P02", extended=extended, stage=f"{case_id}.err42p01_25p02"
        )
        _assert_fixture_rows(h, pg_b, mysql_m, f"{case_id}.err42p01_rows")
        _pg_exec_stmt(h, pg_a, "ROLLBACK", extended=extended, stage=f"{case_id}.err42p01_rb")
        after_err42p01_rb = _pg_probe_state(
            h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=extended, stage=f"{case_id}.after_err42p01_rb", check_unqualified_table="t"
        )
        h.record_stage(
            case_id,
            "failed_tx_42p01_name_resolution_rollback",
            "dual",
            {"first_error": err_42p01, "aborted_error": err_25p02_b, "after_rollback": after_err42p01_rb},
            capability=CAPABILITY,
        )

        # 6) RESET search_path restores 'public' and current_schema() = 'public'
        _pg_exec_stmt(h, pg_a, "RESET search_path", extended=extended, stage=f"{case_id}.reset")
        after_reset = _pg_probe_state(
            h, pg_a, "public", "public", "I", extended=extended, stage=f"{case_id}.after_reset", check_unqualified_table="t"
        )

        pg_diff = _compare_pg_with_ref(
            h,
            case_id,
            pg_ref,
            local_after_commit=after_commit_a,
            local_after_rb=after_rb_pub_a,
            local_err_42601=err_42601,
            local_err_25p02=err_25p02,
            local_err_42p01=err_42p01,
        )
        h.record_case(
            case_id,
            {
                "protocol_mode": mode_label,
                "negotiated_protocol": h.pq.protocol_version(pg_a),
                "path": path_tag,
                "prepared_probe": prep_obs,
                "baseline": base_a,
                "after_commit": after_commit_a,
                "after_rb_pub": after_rb_pub_a,
                "after_rb_cat": after_rb_cat_a,
                "err_42601": err_42601,
                "err_25p02": err_25p02,
                "after_err42601_rb": after_err42601_rb,
                "err_42p01": err_42p01,
                "after_err42p01_rb": after_err42p01_rb,
                "after_reset": after_reset,
                "reference_diff": {"pg": pg_diff, "mysql_ref_present": my_ref is not None},
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        return case_id
    finally:
        if extended:
            try:
                if h.pg_tx_status(pg_a) in ("T", "E"):
                    h.pg_exec(pg_a, "ROLLBACK")
                h.pg_exec(pg_a, f"DEALLOCATE {prep_name}")
            except Exception as err:
                h.cleanup_errors.append(f"deallocate_{prep_name}: {err}")


def _run_raw_wire_pg_set_session(
    h: CoexistHarness,
    mysql_m: MysqlWireClient,
    version: int,
    label: str,
    pg_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    """Separate RawPgWire v3.0/v3.2 Extended Parse/Describe/Bind/Execute/Sync lifecycle verification."""
    case_id = f"t11_pg_raw_wire_{label}"
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    try:
        h.mysql_ok(mysql_m, "SET SESSION sql_mode = ''")

        def exec_wire_ext(sql: str, *, allow_err: bool = False) -> list[tuple[bytes, bytes]]:
            wire.send_msg(b"P", build_parse("", sql, []))
            wire.send_msg(b"D", build_describe("S", ""))
            wire.send_msg(b"B", build_bind("", "", [], [], [0]))
            wire.send_msg(b"E", build_execute("", 0))
            wire.send_msg(b"S", b"")
            msgs = wire.read_until_ready()
            if not allow_err:
                h.check(not any(tag == b"E" for tag, _ in msgs), f"{case_id}: unexpected wire error for {sql!r}: {msgs}")
            return msgs

        def query_wire_scalar(sql: str, expected_col: str) -> tuple[str, dict[str, Any], bytes]:
            msgs = exec_wire_ext(sql)
            row_descs = [parse_row_desc(body) for tag, body in msgs if tag == b"T"]
            h.check(len(row_descs) >= 1 and len(row_descs[0]) == 1, f"{case_id}: wire RowDescription ({sql}): {row_descs}")
            field = row_descs[0][0]
            h.check(field["name"] == expected_col, f"{case_id}: wire col name ({sql}): {field}")
            rows = [parse_data_row(body) for tag, body in msgs if tag == b"D"]
            h.check(len(rows) == 1 and rows[0][0] is not None, f"{case_id}: wire DataRow ({sql}): {rows}")
            val = rows[0][0].decode("utf-8")
            h.check(bool(msgs) and msgs[-1][0] == b"Z", f"{case_id}: wire missing ReadyForQuery: {msgs}")
            return val, field, msgs[-1][1]

        # Baseline
        exec_wire_ext("SET SESSION search_path TO public")
        sp0, sp0_f, tx0 = query_wire_scalar("SHOW search_path", "search_path")
        cs0, cs0_f, _ = query_wire_scalar("SELECT current_schema()", "current_schema")
        h.check(sp0 == "public" and cs0 == "public" and tx0 == b"I", f"{case_id}: baseline mismatch: {sp0}/{cs0}/{tx0}")

        # 1) COMMIT persists
        msgs = exec_wire_ext("BEGIN")
        h.check(msgs[-1] == (b"Z", b"T"), f"{case_id}: BEGIN Z(T): {msgs}")
        exec_wire_ext("SET SESSION search_path TO pg_catalog, public")
        sp1, sp1_f, tx1 = query_wire_scalar("SHOW search_path", "search_path")
        cs1, cs1_f, _ = query_wire_scalar("SELECT current_schema()", "current_schema")
        h.check(sp1 == "pg_catalog, public" and cs1 == "pg_catalog" and tx1 == b"T", f"{case_id}: in_commit: {sp1}/{cs1}/{tx1}")
        _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.mysql_during_commit")
        msgs = exec_wire_ext("COMMIT")
        h.check(msgs[-1] == (b"Z", b"I"), f"{case_id}: COMMIT Z(I): {msgs}")
        sp_ac, sp_ac_f, tx_ac = query_wire_scalar("SHOW search_path", "search_path")
        cs_ac, cs_ac_f, _ = query_wire_scalar("SELECT current_schema()", "current_schema")
        h.check(sp_ac == "pg_catalog, public" and cs_ac == "pg_catalog" and tx_ac == b"I", f"{case_id}: after_commit")

        # 2) ROLLBACK restores
        exec_wire_ext("BEGIN")
        exec_wire_ext("SET SESSION search_path TO pg_catalog")
        sp_in_rb, _, tx_in_rb = query_wire_scalar("SHOW search_path", "search_path")
        h.check(sp_in_rb == "pg_catalog" and tx_in_rb == b"T", f"{case_id}: in_rb")
        msgs = exec_wire_ext("ROLLBACK")
        h.check(msgs[-1] == (b"Z", b"I"), f"{case_id}: ROLLBACK Z(I): {msgs}")
        sp_ar, _, _ = query_wire_scalar("SHOW search_path", "search_path")
        cs_ar, _, _ = query_wire_scalar("SELECT current_schema()", "current_schema")
        h.check(sp_ar == "pg_catalog, public" and cs_ar == "pg_catalog", f"{case_id}: after_rb")

        # 3) Failed transaction (42601) -> Z('E') -> 25P02 -> ROLLBACK restores
        exec_wire_ext("BEGIN")
        exec_wire_ext("SET SESSION search_path TO pg_catalog")
        err_msgs = exec_wire_ext("SET SESSION search_path TO NULL", allow_err=True)
        errs = [parse_error_fields(body) for tag, body in err_msgs if tag == b"E"]
        h.check(len(errs) == 1 and errs[0].get("C") == "42601", f"{case_id}: wire 42601: {errs}")
        h.check(err_msgs[-1] == (b"Z", b"E"), f"{case_id}: wire Z(E) after 42601: {err_msgs}")
        h.check(not any(tag in (b"C", b"D") for tag, _ in err_msgs), f"{case_id}: pseudo-success frame on 42601: {err_msgs}")

        ab_msgs = exec_wire_ext("SHOW search_path", allow_err=True)
        ab_errs = [parse_error_fields(body) for tag, body in ab_msgs if tag == b"E"]
        h.check(len(ab_errs) == 1 and ab_errs[0].get("C") == "25P02", f"{case_id}: wire 25P02: {ab_errs}")
        h.check(ab_msgs[-1] == (b"Z", b"E"), f"{case_id}: wire Z(E) after 25P02: {ab_msgs}")
        _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.mysql_during_abort")

        msgs = exec_wire_ext("ROLLBACK")
        h.check(msgs[-1] == (b"Z", b"I"), f"{case_id}: wire abort ROLLBACK Z(I): {msgs}")
        sp_aer, _, _ = query_wire_scalar("SHOW search_path", "search_path")
        cs_aer, _, _ = query_wire_scalar("SELECT current_schema()", "current_schema")
        h.check(sp_aer == "pg_catalog, public" and cs_aer == "pg_catalog", f"{case_id}: after_abort_rb")

        # 4) RESET search_path & Close unnamed stmt
        exec_wire_ext("RESET search_path")
        sp_rst, _, _ = query_wire_scalar("SHOW search_path", "search_path")
        cs_rst, _, _ = query_wire_scalar("SELECT current_schema()", "current_schema")
        h.check(sp_rst == "public" and cs_rst == "public", f"{case_id}: after_reset")
        wire.send_msg(b"C", build_close("S", ""))
        wire.send_msg(b"S", b"")
        c_msgs = wire.read_until_ready()
        h.check(bool(c_msgs) and c_msgs[-1] == (b"Z", b"I"), f"{case_id}: close Z(I): {c_msgs}")

        if pg_ref is not None:
            ref_sp_f = pg_ref["after_commit"]["show_search_path"]["field_meta"]
            for k in ("name", "oid", "size", "mod", "format", "table", "attribute"):
                h.check(sp_ac_f[k] == ref_sp_f[k], f"{case_id}: wire SHOW field '{k}' vs PG ref")

        h.record_stage(
            case_id,
            "wire_full_lifecycle",
            "pg",
            {
                "wire_version": label,
                "after_commit": {"search_path": sp_ac, "current_schema": cs_ac, "sp_field": sp_ac_f, "cs_field": cs_ac_f},
                "after_rollback": {"search_path": sp_ar, "current_schema": cs_ar},
                "after_abort_rollback": {"search_path": sp_aer, "current_schema": cs_aer},
                "after_reset": {"search_path": sp_rst, "current_schema": cs_rst},
            },
            capability=CAPABILITY,
        )
        h.record_case(
            case_id,
            {
                "wire_version": label,
                "sp_field_meta": sp_ac_f,
                "cs_field_meta": cs_ac_f,
                "after_commit": sp_ac,
                "after_rollback": sp_ar,
                "err_42601": errs[0],
                "err_25p02": ab_errs[0],
                "after_abort_rollback": sp_aer,
                "after_reset": sp_rst,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=both_refs_replayed,
            exact_reference_replayed=both_refs_exact,
        )
        return case_id
    finally:
        h.close_pg_wire(wire)


def _run_mysql_sql_mode_lifecycle(
    h: CoexistHarness,
    pg_a: Any,
    mysql_m: MysqlWireClient,
    mysql_m2: MysqlWireClient,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    """Verify MySQL SET SESSION sql_mode (`ANSI_QUOTES` + `HIGH_NOT_PRECEDENCE`) persists on BOTH
    COMMIT and ROLLBACK with real double-quote parsing probes and zero PG/M2 cross-contamination."""
    case_id = "t11_mysql_set_session_sql_mode_lifecycle"

    h.pg_exec_ok(pg_a, "SET SESSION search_path TO pg_catalog, public")
    _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.pg_init")

    h.mysql_ok(mysql_m, "SET SESSION sql_mode = ''")
    h.mysql_ok(mysql_m2, "SET SESSION sql_mode = ''")
    base_m = _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.base_m", include_prepared=True)
    base_m2 = _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.base_m2")
    h.record_stage(case_id, "baseline", "dual", {"m": base_m, "m2": base_m2}, capability=CAPABILITY)

    # 1) BEGIN -> SET SESSION sql_mode = 'ANSI_QUOTES' -> COMMIT => persists & "v" resolves to column 10
    h.mysql_ok(mysql_m, "BEGIN")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = 'ANSI_QUOTES'")
    in_commit = _mysql_probe_ansi_quotes(
        h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.in_commit", include_prepared=True
    )
    _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.m2_in_commit")
    _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.pg_in_commit", check_unqualified_table="t")
    _assert_fixture_rows(h, pg_a, mysql_m, f"{case_id}.rows_in_commit")

    h.mysql_ok(mysql_m, "COMMIT")
    after_commit = _mysql_probe_ansi_quotes(
        h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.after_commit", include_prepared=True
    )
    _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.m2_after_commit")
    _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.pg_after_commit")
    h.record_stage(case_id, "after_commit_ansi_quotes", "dual", after_commit, capability=CAPABILITY)

    # 2) BEGIN -> SET SESSION sql_mode = '' -> ROLLBACK => STILL persists '' & "v" returns literal 'v'
    h.mysql_ok(mysql_m, "BEGIN")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = ''")
    in_rb_empty = _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.in_rb_empty")
    h.mysql_ok(mysql_m, "ROLLBACK")
    after_rb_empty = _mysql_probe_ansi_quotes(
        h, mysql_m, h.db_d, "", "v", f"{case_id}.after_rb_empty", include_prepared=True
    )
    _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.m2_after_rb_empty")
    _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.pg_after_rb_empty")
    h.record_stage(
        case_id,
        "after_rollback_empty_persists",
        "dual",
        {"in_tx": in_rb_empty, "after_rollback": after_rb_empty},
        capability=CAPABILITY,
    )

    # 3) BEGIN -> SET SESSION sql_mode = 'ANSI_QUOTES' -> ROLLBACK => STILL persists ANSI_QUOTES & "v" = 10
    h.mysql_ok(mysql_m, "BEGIN")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = 'ANSI_QUOTES'")
    in_rb_ansi = _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.in_rb_ansi")
    h.mysql_ok(mysql_m, "ROLLBACK")
    after_rb_ansi = _mysql_probe_ansi_quotes(
        h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.after_rb_ansi", include_prepared=True
    )
    _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.m2_after_rb_ansi")
    _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.pg_after_rb_ansi")
    h.record_stage(
        case_id,
        "after_rollback_ansi_quotes_persists",
        "dual",
        {"in_tx": in_rb_ansi, "after_rollback": after_rb_ansi},
        capability=CAPABILITY,
    )

    # 4) BEGIN -> SET SESSION sql_mode = 'HIGH_NOT_PRECEDENCE' -> ROLLBACK => STILL persists (retained variant)
    h.mysql_ok(mysql_m, "BEGIN")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = 'HIGH_NOT_PRECEDENCE'")
    h.mysql_ok(mysql_m, "ROLLBACK")
    after_rb_hnp = _mysql_probe_ansi_quotes(
        h, mysql_m, h.db_d, "HIGH_NOT_PRECEDENCE", "v", f"{case_id}.after_rb_hnp"
    )
    h.record_stage(case_id, "after_rollback_high_not_precedence", "mysql", after_rb_hnp, capability=CAPABILITY)

    # 5) Invalid sql_mode returns 1231 / 42000, retains HIGH_NOT_PRECEDENCE, zero pollution, recovers cleanly
    bad_raw = mysql_m.query("SET SESSION sql_mode = 'PG20_NONEXISTENT_SQL_MODE'")
    bad_err = _assert_mysql_error_clean(h, bad_raw, 1231, "42000", f"{case_id}.invalid_sql_mode")
    retained_after_err = _mysql_probe_ansi_quotes(
        h, mysql_m, h.db_d, "HIGH_NOT_PRECEDENCE", "v", f"{case_id}.retained_after_err"
    )
    _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.pg_after_err")
    _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.m2_after_err")

    h.mysql_ok(mysql_m, "SET SESSION sql_mode = ''")
    recovered = _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.recovered", include_prepared=True)
    _assert_fixture_rows(h, pg_a, mysql_m, f"{case_id}.post_recovery")
    h.record_stage(
        case_id,
        "invalid_sql_mode_and_recovery",
        "dual",
        {"first_error": bad_err, "retained": retained_after_err, "recovered": recovered},
        capability=CAPABILITY,
    )

    my_diff = _compare_mysql_with_ref(
        h,
        case_id,
        my_ref,
        local_after_commit=after_commit,
        local_after_rb_empty=after_rb_empty,
        local_after_rb_ansi=after_rb_ansi,
        local_invalid=bad_err,
    )

    h.record_case(
        case_id,
        {
            "baseline": base_m,
            "in_commit": in_commit,
            "after_commit": after_commit,
            "after_rb_empty": after_rb_empty,
            "after_rb_ansi": after_rb_ansi,
            "after_rb_hnp": after_rb_hnp,
            "invalid_sql_mode": bad_err,
            "recovered": recovered,
            "reference_diff": my_diff,
        },
        category="business",
        capability=CAPABILITY,
        dialect="dual",
        local_passed=True,
        reference_replayed=both_refs_replayed,
        exact_reference_replayed=both_refs_exact,
    )
    return case_id


def _run_alternation_a_m_a(
    h: CoexistHarness,
    pg_a: Any,
    pg_b: Any,
    mysql_m: MysqlWireClient,
    mysql_m2: MysqlWireClient,
    orig_sql_mode: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    """True A -> M -> A alternation: mutate ONLY ONE side per step, verify all 4 sessions
    (A, B, M, M2) and distinguishable behavior queries after every step."""
    case_id = "t11_alternation_a_m_a"

    h.pg_exec_ok(pg_a, "SET SESSION search_path TO public")
    h.pg_exec_ok(pg_b, "SET SESSION search_path TO public")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = ''")
    h.mysql_ok(mysql_m2, "SET SESSION sql_mode = ''")

    # Step 0: baseline
    s0 = {
        "a": _pg_probe_state(h, pg_a, "public", "public", "I", extended=False, stage=f"{case_id}.s0.a", check_unqualified_table="t"),
        "b": _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.s0.b"),
        "m": _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.s0.m"),
        "m2": _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.s0.m2"),
    }
    h.record_stage(case_id, "step0_baseline", "dual", s0, capability=CAPABILITY)

    # Step 1 (only A): A BEGIN -> SET SESSION search_path TO pg_catalog, public -> COMMIT
    h.pg_exec_ok(pg_a, "BEGIN")
    h.pg_exec_ok(pg_a, "SET SESSION search_path TO pg_catalog, public")
    h.pg_exec_ok(pg_a, "COMMIT")
    s1 = {
        "a": _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.s1.a", check_unqualified_table="t"),
        "b": _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.s1.b"),
        "m": _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.s1.m"),
        "m2": _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.s1.m2"),
    }
    h.record_stage(case_id, "step1_only_a_commit", "dual", s1, capability=CAPABILITY)

    # Step 2 (only M): M BEGIN -> SET SESSION sql_mode = 'ANSI_QUOTES' -> COMMIT
    h.mysql_ok(mysql_m, "BEGIN")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = 'ANSI_QUOTES'")
    h.mysql_ok(mysql_m, "COMMIT")
    s2 = {
        "a": _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.s2.a", check_unqualified_table="t"),
        "b": _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.s2.b"),
        "m": _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.s2.m", include_prepared=True),
        "m2": _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.s2.m2"),
    }
    h.record_stage(case_id, "step2_only_m_commit_ansi_quotes", "dual", s2, capability=CAPABILITY)

    # Step 3 (only A): A BEGIN -> SET SESSION search_path TO public -> ROLLBACK (restores pg_catalog, public)
    h.pg_exec_ok(pg_a, "BEGIN")
    h.pg_exec_ok(pg_a, "SET SESSION search_path TO public")
    s3_mid = {
        "a": _pg_probe_state(h, pg_a, "public", "public", "T", extended=False, stage=f"{case_id}.s3_mid.a"),
        "m": _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.s3_mid.m"),
    }
    h.pg_exec_ok(pg_a, "ROLLBACK")
    s3 = {
        "mid": s3_mid,
        "a": _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.s3.a", check_unqualified_table="t"),
        "b": _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.s3.b"),
        "m": _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.s3.m"),
        "m2": _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.s3.m2"),
    }
    h.record_stage(case_id, "step3_only_a_rollback", "dual", s3, capability=CAPABILITY)

    # Step 4 (only M): M BEGIN -> SET SESSION sql_mode = '' -> ROLLBACK (persists '')
    h.mysql_ok(mysql_m, "BEGIN")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = ''")
    h.mysql_ok(mysql_m, "ROLLBACK")
    s4 = {
        "a": _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.s4.a"),
        "b": _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.s4.b"),
        "m": _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.s4.m"),
        "m2": _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.s4.m2"),
    }
    h.record_stage(case_id, "step4_only_m_rollback_persists", "dual", s4, capability=CAPABILITY)

    # Step 5 (only A): failed tx 42601 -> check peers -> ROLLBACK -> restore initial settings
    h.pg_exec_ok(pg_a, "BEGIN")
    h.pg_exec_ok(pg_a, "SET SESSION search_path TO pg_catalog")
    err_a = _pg_exec_expect_err(h, pg_a, "SET SESSION search_path TO NULL", "42601", extended=False, stage=f"{case_id}.s5.err")
    h.check(h.pg_tx_status(pg_a) == "E", f"{case_id}: s5 tx E")
    _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.s5.m_during_e")
    _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.s5.b_during_e")
    h.pg_exec_ok(pg_a, "ROLLBACK")
    s5_after_rb = _pg_probe_state(
        h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.s5.after_rb", check_unqualified_table="t"
    )

    h.pg_exec_ok(pg_a, "RESET search_path")
    escaped_orig = orig_sql_mode.replace("'", "''")
    h.mysql_ok(mysql_m, f"SET SESSION sql_mode = '{escaped_orig}'")
    restored_m, _ = _mysql_get_sql_mode(h, mysql_m, f"{case_id}.restored_m")
    h.check(restored_m == orig_sql_mode, f"{case_id}: restored M sql_mode mismatch")
    _pg_probe_state(h, pg_a, "public", "public", "I", extended=False, stage=f"{case_id}.restored_a", check_unqualified_table="t")
    h.record_stage(
        case_id,
        "step5_only_a_error_and_restore",
        "dual",
        {"err_a": err_a, "after_rb": s5_after_rb, "restored_m_sql_mode": restored_m},
        capability=CAPABILITY,
    )

    h.record_case(
        case_id,
        {
            "order": "A -> M -> A -> M -> A",
            "step1_a_commit": s1["a"]["show_search_path"]["value"],
            "step2_m_commit": s2["m"]["sql_mode"]["value"],
            "step3_a_rollback": s3["a"]["show_search_path"]["value"],
            "step4_m_rollback": s4["m"]["sql_mode"]["value"],
            "step5_a_err_sqlstate": err_a["sqlstate"],
            "step5_a_after_rb": s5_after_rb["show_search_path"]["value"],
            "pg_ref_replayed": pg_ref is not None,
            "mysql_ref_replayed": my_ref is not None,
        },
        category="business",
        capability=CAPABILITY,
        dialect="dual",
        local_passed=True,
        reference_replayed=both_refs_replayed,
        exact_reference_replayed=both_refs_exact,
    )
    return case_id


def _run_alternation_m_a_m(
    h: CoexistHarness,
    pg_a: Any,
    pg_b: Any,
    mysql_m: MysqlWireClient,
    mysql_m2: MysqlWireClient,
    orig_sql_mode: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    both_refs_replayed: bool,
    both_refs_exact: bool,
) -> str:
    """True M -> A -> M alternation (reverse order): mutate ONLY ONE side per step, verify all 4
    sessions and distinguishable behavior queries after every step."""
    case_id = "t11_alternation_m_a_m"

    h.pg_exec_ok(pg_a, "SET SESSION search_path TO public")
    h.pg_exec_ok(pg_b, "SET SESSION search_path TO public")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = ''")
    h.mysql_ok(mysql_m2, "SET SESSION sql_mode = ''")

    # Step 1 (only M): M BEGIN -> SET SESSION sql_mode = 'ANSI_QUOTES' -> ROLLBACK (persists!)
    h.mysql_ok(mysql_m, "BEGIN")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = 'ANSI_QUOTES'")
    h.mysql_ok(mysql_m, "ROLLBACK")
    s1 = {
        "m": _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.s1.m", include_prepared=True),
        "m2": _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.s1.m2"),
        "a": _pg_probe_state(h, pg_a, "public", "public", "I", extended=False, stage=f"{case_id}.s1.a", check_unqualified_table="t"),
        "b": _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.s1.b"),
    }
    h.record_stage(case_id, "step1_only_m_rollback_ansi_quotes", "dual", s1, capability=CAPABILITY)

    # Step 2 (only A): A BEGIN -> SET SESSION search_path TO pg_catalog, public -> COMMIT
    h.pg_exec_ok(pg_a, "BEGIN")
    h.pg_exec_ok(pg_a, "SET SESSION search_path TO pg_catalog, public")
    h.pg_exec_ok(pg_a, "COMMIT")
    s2 = {
        "m": _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.s2.m"),
        "m2": _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.s2.m2"),
        "a": _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.s2.a", check_unqualified_table="t"),
        "b": _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.s2.b"),
    }
    h.record_stage(case_id, "step2_only_a_commit", "dual", s2, capability=CAPABILITY)

    # Step 3 (only M): invalid sql_mode -> 1231/42000 -> verify original ANSI_QUOTES retained before recovery
    bad_m = mysql_m.query("SET SESSION sql_mode = 'PG20_NONEXISTENT_SQL_MODE'")
    err_m = _assert_mysql_error_clean(h, bad_m, 1231, "42000", f"{case_id}.s3.err_m")
    s3 = {
        "err_m": err_m,
        "m": _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.s3.m"),
        "m2": _mysql_probe_ansi_quotes(h, mysql_m2, h.db_d, "", "v", f"{case_id}.s3.m2"),
        "a": _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.s3.a"),
        "b": _pg_probe_state(h, pg_b, "public", "public", "I", extended=False, stage=f"{case_id}.s3.b"),
    }
    h.record_stage(case_id, "step3_only_m_invalid_retains_orig", "dual", s3, capability=CAPABILITY)

    # Step 4 (only A): failed 42P01 tx under search_path = 'pg_catalog' -> ROLLBACK restores 'pg_catalog, public'
    h.pg_exec_ok(pg_a, "BEGIN")
    h.pg_exec_ok(pg_a, "SET SESSION search_path TO pg_catalog")
    err_42p01 = _pg_exec_expect_err(
        h, pg_a, "SELECT id, v FROM t ORDER BY id", "42P01", extended=False, stage=f"{case_id}.s4.err_42p01"
    )
    h.check(h.pg_tx_status(pg_a) == "E", f"{case_id}: s4 expected tx E")
    _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "ANSI_QUOTES", "10", f"{case_id}.s4.m_during_e")
    _assert_fixture_rows(h, pg_b, mysql_m, f"{case_id}.s4.rows_during_e")
    h.pg_exec_ok(pg_a, "ROLLBACK")
    s4_a = _pg_probe_state(
        h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.s4.a_after_rb", check_unqualified_table="t"
    )
    h.record_stage(
        case_id,
        "step4_only_a_42p01_rollback",
        "dual",
        {"err_42p01": err_42p01, "a_after_rb": s4_a},
        capability=CAPABILITY,
    )

    # Step 5 (only M): commit back to '' and restore initial settings
    h.mysql_ok(mysql_m, "BEGIN")
    h.mysql_ok(mysql_m, "SET SESSION sql_mode = ''")
    h.mysql_ok(mysql_m, "COMMIT")
    s5_m = _mysql_probe_ansi_quotes(h, mysql_m, h.db_d, "", "v", f"{case_id}.s5.m")
    _pg_probe_state(h, pg_a, "pg_catalog, public", "pg_catalog", "I", extended=False, stage=f"{case_id}.s5.a")

    h.pg_exec_ok(pg_a, "RESET search_path")
    escaped_orig = orig_sql_mode.replace("'", "''")
    h.mysql_ok(mysql_m, f"SET SESSION sql_mode = '{escaped_orig}'")
    restored_m, _ = _mysql_get_sql_mode(h, mysql_m, f"{case_id}.restored_m")
    h.check(restored_m == orig_sql_mode, f"{case_id}: restored M sql_mode mismatch")
    _pg_probe_state(h, pg_a, "public", "public", "I", extended=False, stage=f"{case_id}.restored_a", check_unqualified_table="t")
    h.record_stage(
        case_id,
        "step5_only_m_commit_and_restore",
        "dual",
        {"s5_m": s5_m, "restored_m_sql_mode": restored_m},
        capability=CAPABILITY,
    )

    h.record_case(
        case_id,
        {
            "order": "M -> A -> M -> A -> M",
            "step1_m_rollback": s1["m"]["sql_mode"]["value"],
            "step2_a_commit": s2["a"]["show_search_path"]["value"],
            "step3_m_err_code": err_m["error_code"],
            "step3_m_retained": s3["m"]["sql_mode"]["value"],
            "step4_a_42p01_sqlstate": err_42p01["sqlstate"],
            "step4_a_after_rb": s4_a["show_search_path"]["value"],
            "step5_m_commit": s5_m["sql_mode"]["value"],
            "pg_ref_replayed": pg_ref is not None,
            "mysql_ref_replayed": my_ref is not None,
        },
        category="business",
        capability=CAPABILITY,
        dialect="dual",
        local_passed=True,
        reference_replayed=both_refs_replayed,
        exact_reference_replayed=both_refs_exact,
    )
    return case_id


def _verify_independent_cleanup(
    h: CoexistHarness, orig_sql_mode: str
) -> dict[str, Any]:
    """Open fresh independent PG and MySQL connections after closing worker sessions to verify
    default session settings, clean tx state, and intact D.t / E.t rows."""
    pg_obs = h.open_pg(dbname=h.db_d)
    my_obs = h.open_mysql(database=h.db_d)
    try:
        h.configure_rc_isolation(pg_obs, my_obs)
        pg_state = _pg_probe_state(
            h, pg_obs, "public", "public", "I", extended=False, stage="cleanup.pg_fresh", check_unqualified_table="t"
        )
        my_mode, my_mode_obs = _mysql_get_sql_mode(h, my_obs, "cleanup.my_fresh")
        h.check(
            my_mode == orig_sql_mode,
            f"cleanup: fresh MySQL sql_mode expected {orig_sql_mode!r}, got {my_mode!r}",
        )
        rows = _assert_fixture_rows(h, pg_obs, my_obs, "cleanup.rows")
        return {
            "pg_backend_pid": h.pq.backend_pid(pg_obs),
            "mysql_connection_id": my_obs.connection_id,
            "pg_fresh_state": pg_state,
            "mysql_fresh_sql_mode": my_mode_obs,
            "fixture_rows": rows,
        }
    finally:
        h.close_pg(pg_obs)
        h.close_mysql(my_obs)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        TASK_ID, pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        pg_ref_results, pg_ref_exact = _replay_pg_reference(h)
        my_ref_results = _replay_mysql_reference(h)
        both_refs_replayed = (pg_ref_results is not None) and (my_ref_results is not None)
        both_refs_exact = pg_ref_exact and (my_ref_results is not None)

        mysql_m = h.open_mysql(database=db_d)
        mysql_m2 = h.open_mysql(database=db_d)
        pg_b = h.open_pg(dbname=db_d)
        pg_init = h.open_pg(dbname=db_d)
        orig_sql_mode = ""
        business_case_ids: list[str] = []

        try:
            orig_sql_mode, _ = _mysql_get_sql_mode(h, mysql_m, "init.orig_sql_mode")
            h.configure_rc_isolation(pg_b, mysql_m)
            h.configure_rc_isolation(pg_init, mysql_m2)

            identity = _verify_identity_and_mapping(h, pg_init, pg_b, mysql_m, mysql_m2)
            h.record_case(
                "t11_same_server_identity_and_mapping",
                identity,
                category="probe",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=True,
                reference_replayed=both_refs_replayed,
                exact_reference_replayed=both_refs_exact,
                cleanup_verified=True,
            )
            h.close_pg(pg_init)
            pg_init = None

            # 1) PG SET SESSION search_path lifecycle across libpq modes (default/3.0/3.2) x (simple/extended)
            for mode_label, extra_params in h.protocol_modes():
                pg_a = h.open_pg(dbname=db_d, extra_params=extra_params)
                try:
                    h.pg_exec_ok(pg_a, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                    for extended in (False, True):
                        cid = _run_pg_lifecycle_sequence(
                            h,
                            pg_a,
                            pg_b,
                            mysql_m,
                            mode_label,
                            extended,
                            pg_ref_results,
                            my_ref_results,
                            both_refs_replayed,
                            both_refs_exact,
                        )
                        business_case_ids.append(cid)
                finally:
                    try:
                        if h.pg_tx_status(pg_a) in ("T", "E"):
                            h.pg_exec(pg_a, "ROLLBACK")
                        h.pg_exec(pg_a, "RESET search_path")
                    except Exception as err:
                        h.cleanup_errors.append(f"restore_pg_a({mode_label}): {err}")
                    h.close_pg(pg_a)

            # 2) Separate Raw PG Wire v3.0 & v3.2 verification
            for ver, lbl in ((PROTOCOL_VERSION_30, "3.0"), (PROTOCOL_VERSION_32, "3.2")):
                cid = _run_raw_wire_pg_set_session(
                    h, mysql_m, ver, lbl, pg_ref_results, both_refs_replayed, both_refs_exact
                )
                business_case_ids.append(cid)

            # 3) MySQL SET SESSION sql_mode (`ANSI_QUOTES` + `HIGH_NOT_PRECEDENCE`) COMMIT & ROLLBACK lifecycle
            pg_obs = h.open_pg(dbname=db_d)
            try:
                h.pg_exec_ok(pg_obs, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                business_case_ids.append(
                    _run_mysql_sql_mode_lifecycle(
                        h, pg_obs, mysql_m, mysql_m2, my_ref_results, both_refs_replayed, both_refs_exact
                    )
                )
                # 4) True A -> M -> A alternation
                business_case_ids.append(
                    _run_alternation_a_m_a(
                        h,
                        pg_obs,
                        pg_b,
                        mysql_m,
                        mysql_m2,
                        orig_sql_mode,
                        pg_ref_results,
                        my_ref_results,
                        both_refs_replayed,
                        both_refs_exact,
                    )
                )
                # 5) True M -> A -> M alternation
                business_case_ids.append(
                    _run_alternation_m_a_m(
                        h,
                        pg_obs,
                        pg_b,
                        mysql_m,
                        mysql_m2,
                        orig_sql_mode,
                        pg_ref_results,
                        my_ref_results,
                        both_refs_replayed,
                        both_refs_exact,
                    )
                )
            finally:
                try:
                    if h.pg_tx_status(pg_obs) in ("T", "E"):
                        h.pg_exec(pg_obs, "ROLLBACK")
                    h.pg_exec(pg_obs, "RESET search_path")
                except Exception as err:
                    h.cleanup_errors.append(f"restore_pg_obs: {err}")
                h.close_pg(pg_obs)
        finally:
            if pg_init is not None:
                try:
                    if h.pg_tx_status(pg_init) in ("T", "E"):
                        h.pg_exec(pg_init, "ROLLBACK")
                    h.pg_exec(pg_init, "RESET search_path")
                except Exception as err:
                    h.cleanup_errors.append(f"restore_pg_init: {err}")
                h.close_pg(pg_init)
            escaped_orig = orig_sql_mode.replace("'", "''")
            for lbl, mconn in (("mysql_m", mysql_m), ("mysql_m2", mysql_m2)):
                try:
                    mconn.query("ROLLBACK")
                    mconn.query(f"SET SESSION sql_mode = '{escaped_orig}'")
                except Exception as err:
                    h.cleanup_errors.append(f"restore_{lbl}: {err}")
                h.close_mysql(mconn)
            try:
                if h.pg_tx_status(pg_b) in ("T", "E"):
                    h.pg_exec(pg_b, "ROLLBACK")
                h.pg_exec(pg_b, "RESET search_path")
            except Exception as err:
                h.cleanup_errors.append(f"restore_pg_b: {err}")
            h.close_pg(pg_b)

        cleanup_obs = _verify_independent_cleanup(h, orig_sql_mode)
        h.record_case(
            "t11_independent_cleanup_verify",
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

    print(
        json.dumps(
            {
                "task_id": TASK_ID,
                "passed": len(h.passed_cases),
                "unique": len(set(h.passed_cases)),
                "business_unique": len(business_case_ids),
                "assertions": h.assertion_count,
                "unverified": h.unverified,
            },
            ensure_ascii=False,
        ),
        flush=True,
    )


if __name__ == "__main__":
    main()
