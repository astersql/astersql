# Copyright 2026 AsterSQL.
"""Task 23: Dual-entry coexistence acceptance under PG COPY OUT budget limit.

Consumes Task 18's frozen cumulative output budget (`CopyOutBudget::max_total_output_bytes`)
with `L = PG20_LIMIT_BYTES` (exact 10-row `CopyData` payload bytes of `public.bulk_limit`)
and exercises BOTH:
1. Original budget-varying control group (`L+1`, `L`, `L-1` budgets against fixed `L` rows)
   across PG wire `3.0` and `3.2`, using `CopyOutBarrierPoint::AfterRowEmitted { after_rows: 9 }`
   so persistent MySQL connection `M` completes real reads strictly DURING the pre-decision window.
2. Fixed-budget `L` boundary group (`max_total_output_bytes` strictly fixed at `L` across all
   three rounds, adjusting ONLY row 10's payload by -1 / 0 / +1 bytes to construct `L-1`, `L`,
   and `L+1`) across PG wire `3.0` and `3.2`, holding the 9-row prefix via `AfterRowEmitted(9)`
   while `M` completes 3 `COM_QUERY` + 1 `COM_STMT_EXECUTE` reads on `D.t_null` plus `D.t`/`E.t`,
   proving `M` finished BEFORE release and verifying `L-1` / `L` succeed while `L+1` is safely
   rejected (`54000`, zero fake `CopyDone`/`CommandComplete`, zero unexpected EOF) and reclaimed
   within the frozen deadline.
3. Post-restore recovery (`budget_restore`): proves the previously rejected `L+1` COPY payload
   and restored `L` COPY payload plus fresh `libpq` (`default`/`3.0`/`3.2`) Simple/Extended/
   Prepared queries succeed while the SAME persistent MySQL connection `M` remains healthy.
4. Isolated PostgreSQL 18 and MySQL 8 reference differential calibration with verified cleanup.
"""
from __future__ import annotations

import ctypes as c
import hashlib
import os
import struct
import sys
import time
import json
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg20_coexist_common import (  # noqa: E402
    MYSQL_TYPE_LONG,
    MYSQL_TYPE_STRING,
    MYSQL_TYPE_VAR_STRING,
    MYSQL_TYPE_VARCHAR,
    OID_INT4,
    PGRES_COMMAND_OK,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
    MysqlWireClient,
    RawPgWire,
    mysql_col_meta,
    observe,
    parse_coexist_args,
    parse_data_row,
    parse_error_fields,
    pg_field_meta,
    redact_text,
)

PGRES_COPY_OUT = 3

LIMIT_TOTAL_ROWS = 10
LIMIT_PREFIX_ROWS = int(os.environ.get("PG20_LIMIT_PREFIX_ROWS", "9"))
LIMIT_PAYLOAD_SUFFIX_LEN = 30
POLICY_VERSION = os.environ.get("PG20_LIMIT_POLICY_VERSION", "pg18-lifecycle-task36-v1")
RECLAIM_DEADLINE_MS = int(os.environ.get("PG20_LIMIT_RECLAIM_DEADLINE_MS", "5000"))
DEFAULT_MAX_TOTAL_OUTPUT_BYTES = int(
    os.environ.get("PG20_LIMIT_DEFAULT_MAX_TOTAL_OUTPUT_BYTES", str(256 * 1024 * 1024))
)
MAX_BUFFERED_BYTES = int(os.environ.get("PG20_LIMIT_MAX_BUFFERED_BYTES", str(8 * 1024 * 1024)))

CAPABILITY = "WIRE-LIFECYCLE+DIALECT-IDENTITY-COEXIST"
_MYSQL_STR_TYPES = {MYSQL_TYPE_VARCHAR, MYSQL_TYPE_VAR_STRING, MYSQL_TYPE_STRING}


def expected_limit_row(row_id: int, last_row_delta: int = 0) -> tuple[int, str]:
    suffix_len = LIMIT_PAYLOAD_SUFFIX_LEN + (last_row_delta if row_id == LIMIT_TOTAL_ROWS else 0)
    assert suffix_len > 0, f"invalid suffix_len={suffix_len}"
    return (row_id, f"{row_id:02d}_{'a' * suffix_len}")


def expected_copy_bytes_and_sha256(last_row_delta: int = 0) -> tuple[int, str]:
    total_bytes = 0
    digest = hashlib.sha256()
    for row_id in range(1, LIMIT_TOTAL_ROWS + 1):
        rid, payload = expected_limit_row(row_id, last_row_delta=last_row_delta)
        raw = f"{rid}\t{payload}\n".encode("utf-8")
        total_bytes += len(raw)
        digest.update(raw)
    return total_bytes, digest.hexdigest()


def expected_prefix_bytes() -> int:
    total = 0
    for row_id in range(1, LIMIT_PREFIX_ROWS + 1):
        rid, payload = expected_limit_row(row_id)
        total += len(f"{rid}\t{payload}\n".encode("utf-8"))
    return total


def read_rust_checkpoint(evidence_dir: Path, checkpoint_name: str) -> dict[str, Any]:
    path = evidence_dir / "rust_checkpoints.jsonl"
    if not path.exists():
        return {}
    matched: dict[str, Any] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        item = json.loads(line)
        if item.get("checkpoint") == checkpoint_name:
            matched = item
    return matched


def parse_copy_text_row(h: CoexistHarness, body: bytes) -> tuple[int, str]:
    text = body.decode("utf-8")
    h.check(text.endswith("\n"), f"COPY text row missing trailing LF: {text!r}")
    parts = text[:-1].split("\t")
    h.check(len(parts) == 2, f"expected 2 COPY columns, got {len(parts)}: {text!r}")
    return (int(parts[0]), parts[1])


def verify_copy_out_header(
    h: CoexistHarness, body: bytes, expected_cols: int = 2
) -> dict[str, Any]:
    h.check(len(body) >= 3, f"CopyOutResponse too short: {body!r}")
    overall_fmt = body[0]
    (ncols,) = struct.unpack_from("!H", body, 1)
    h.check(overall_fmt == 0, f"expected text COPY OUT format 0, got {overall_fmt}")
    h.check(ncols == expected_cols, f"expected {expected_cols} columns, got {ncols}")
    col_fmts = list(struct.unpack_from(f"!{ncols}H", body, 3))
    h.check(col_fmts == [0] * expected_cols, f"unexpected COPY column formats: {col_fmts}")
    return {"overall_format": overall_fmt, "num_columns": ncols, "column_formats": col_fmts}


def verify_mysql_t_null_columns(
    h: CoexistHarness, columns: list[dict[str, Any]], context: str
) -> None:
    h.check(len(columns) == 3, f"{context}: expected 3 columns for D.t_null, got {columns!r}")
    h.check([c["name"] for c in columns] == ["id", "v", "note"], f"{context}: {columns!r}")
    h.check(columns[0]["type_code"] == MYSQL_TYPE_LONG, f"{context}: col0={columns[0]!r}")
    h.check(columns[1]["type_code"] == MYSQL_TYPE_LONG, f"{context}: col1={columns[1]!r}")
    h.check(columns[2]["type_code"] in _MYSQL_STR_TYPES, f"{context}: col2={columns[2]!r}")
    for col in columns:
        for key in (
            "catalog",
            "schema",
            "table",
            "org_table",
            "name",
            "org_name",
            "charset",
            "length",
            "type_code",
            "flags",
            "decimals",
        ):
            h.check(key in col, f"{context}: missing ColumnDefinition41 field {key} in {col!r}")


def mysql_read_t_null(
    h: CoexistHarness,
    m_conn: MysqlWireClient,
    expected_conn_id: int,
    phase: str,
    target_db: str | None = None,
) -> dict[str, Any]:
    db_name = target_db or h.db_d
    sql = f"SELECT id, v, note FROM `{db_name}`.`t_null` WHERE id = 1"
    h.check(
        m_conn.connection_id == expected_conn_id,
        f"{phase}: persistent M connection_id drifted {m_conn.connection_id} != {expected_conn_id}",
    )
    start_ts = round(time.time(), 6)
    t0 = time.perf_counter()
    res = h.mysql_ok(m_conn, sql)
    elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 3)
    end_ts = round(time.time(), 6)
    h.check(res["error_code"] == 0, f"{phase}: unexpected MySQL error_code={res['error_code']}")
    h.check(res["rows"] == [["1", "10", None]], f"{phase}: rows={res['rows']!r}")
    cols = mysql_col_meta(res)
    verify_mysql_t_null_columns(h, cols, phase)
    h.check(
        elapsed_ms < RECLAIM_DEADLINE_MS,
        f"{phase}: MySQL read exceeded deadline {elapsed_ms}ms >= {RECLAIM_DEADLINE_MS}ms",
    )
    return {
        "phase": phase,
        "sql": sql,
        "prepared": False,
        "connection_id": m_conn.connection_id,
        "start_ts": start_ts,
        "end_ts": end_ts,
        "elapsed_ms": elapsed_ms,
        "error_count": 0,
        "warnings": res["warnings"],
        "status_flags": res["status_flags"],
        "rows": res["rows"],
        "columns": cols,
    }


def mysql_read_t_null_prepared(
    h: CoexistHarness,
    m_conn: MysqlWireClient,
    expected_conn_id: int,
    phase: str,
    target_db: str | None = None,
) -> dict[str, Any]:
    db_name = target_db or h.db_d
    sql = f"SELECT id, v, note FROM `{db_name}`.`t_null` WHERE id = ?"
    h.check(
        m_conn.connection_id == expected_conn_id,
        f"{phase}: persistent M connection_id drifted {m_conn.connection_id} != {expected_conn_id}",
    )
    start_ts = round(time.time(), 6)
    t0 = time.perf_counter()
    prep = m_conn.stmt_prepare(sql)
    h.check(prep["ok"], f"{phase}: COM_STMT_PREPARE failed: {prep!r}")
    stmt_id = prep["stmt_id"]
    try:
        exec_res = m_conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 3)
        end_ts = round(time.time(), 6)
        h.check(exec_res["ok"], f"{phase}: COM_STMT_EXECUTE failed: {exec_res!r}")
        h.check(
            exec_res["error_code"] == 0,
            f"{phase}: unexpected prepared error_code={exec_res['error_code']}",
        )
        h.check(exec_res["rows"] == [["1", "10", None]], f"{phase}: rows={exec_res['rows']!r}")
        cols = mysql_col_meta(exec_res)
        verify_mysql_t_null_columns(h, cols, phase)
        h.check(
            elapsed_ms < RECLAIM_DEADLINE_MS,
            f"{phase}: prepared MySQL read exceeded deadline {elapsed_ms}ms >= {RECLAIM_DEADLINE_MS}ms",
        )
    finally:
        m_conn.stmt_close(stmt_id)
    return {
        "phase": phase,
        "sql": sql,
        "prepared": True,
        "connection_id": m_conn.connection_id,
        "start_ts": start_ts,
        "end_ts": end_ts,
        "elapsed_ms": elapsed_ms,
        "error_count": 0,
        "warnings": exec_res["warnings"],
        "status_flags": exec_res["status_flags"],
        "rows": exec_res["rows"],
        "columns": cols,
    }


def mysql_read_t(
    h: CoexistHarness,
    m_conn: MysqlWireClient,
    expected_conn_id: int,
    db_name: str,
    expected_v: int,
    phase: str,
) -> dict[str, Any]:
    sql = f"SELECT id, v FROM `{db_name}`.`t` WHERE id = 1"
    h.check(
        m_conn.connection_id == expected_conn_id,
        f"{phase}: persistent M connection_id drifted {m_conn.connection_id} != {expected_conn_id}",
    )
    start_ts = round(time.time(), 6)
    t0 = time.perf_counter()
    res = h.mysql_ok(m_conn, sql)
    elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 3)
    end_ts = round(time.time(), 6)
    h.check(res["error_code"] == 0, f"{phase}: unexpected error_code={res['error_code']}")
    h.check(res["rows"] == [["1", str(expected_v)]], f"{phase}: {db_name}.t={res['rows']!r}")
    cols = mysql_col_meta(res)
    h.check([col["name"] for col in cols] == ["id", "v"], f"{phase}: cols={cols!r}")
    h.check(
        elapsed_ms < RECLAIM_DEADLINE_MS,
        f"{phase}: MySQL read exceeded deadline {elapsed_ms}ms >= {RECLAIM_DEADLINE_MS}ms",
    )
    return {
        "phase": phase,
        "sql": sql,
        "connection_id": m_conn.connection_id,
        "start_ts": start_ts,
        "end_ts": end_ts,
        "elapsed_ms": elapsed_ms,
        "error_count": 0,
        "warnings": res["warnings"],
        "status_flags": res["status_flags"],
        "rows": res["rows"],
        "columns": cols,
    }


def set_bulk_limit_last_row(h: CoexistHarness, last_row_delta: int) -> str:
    """Update ONLY row id=10 of D.bulk_limit via a short-lived admin MySQL connection."""
    _, payload = expected_limit_row(LIMIT_TOTAL_ROWS, last_row_delta=last_row_delta)
    admin = h.open_mysql(h.db_d)
    try:
        h.mysql_ok(
            admin,
            f"UPDATE `{h.db_d}`.`bulk_limit` SET payload = '{payload}' WHERE id = {LIMIT_TOTAL_ROWS}",
        )
        chk = h.mysql_ok(
            admin,
            f"SELECT id, payload FROM `{h.db_d}`.`bulk_limit` WHERE id = {LIMIT_TOTAL_ROWS}",
        )
        h.check(
            chk["rows"] == [[str(LIMIT_TOTAL_ROWS), payload]],
            f"failed to set bulk_limit row 10 (delta={last_row_delta}): {chk!r}",
        )
    finally:
        h.close_mysql(admin)
    return payload


def wire_simple_query_ok(
    h: CoexistHarness, wire: RawPgWire, sql: str
) -> tuple[list[tuple[bytes, bytes]], str]:
    wire.send_msg(b"Q", sql.encode("utf-8") + b"\x00")
    msgs = wire.read_until_ready()
    h.check(bool(msgs) and msgs[-1][0] == b"Z", f"missing ReadyForQuery for {sql!r}: {msgs!r}")
    for tag, body in msgs:
        if tag == b"E":
            raise AssertionError(f"unexpected PG wire error for {sql!r}: {parse_error_fields(body)}")
    return msgs, msgs[-1][1].decode("ascii", errors="replace")


def wire_configure_rc(h: CoexistHarness, wire: RawPgWire) -> None:
    _, tx = wire_simple_query_ok(
        h, wire, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"
    )
    h.check(tx == "I", f"expected ReadyForQuery(I), got {tx!r}")
    msgs, tx = wire_simple_query_ok(h, wire, "SHOW transaction_isolation")
    h.check(tx == "I", f"expected ReadyForQuery(I), got {tx!r}")
    data_rows = [parse_data_row(body) for tag, body in msgs if tag == b"D"]
    h.check(data_rows == [[b"read committed"]], f"unexpected PG wire isolation: {data_rows!r}")


def libpq_copy_out_all(
    h: CoexistHarness, conn: Any, sql: str, context: str
) -> tuple[list[bytes], dict[str, Any]]:
    get_copy = h.pq._lib.PQgetCopyData
    get_copy.restype = c.c_int
    get_copy.argtypes = [c.c_void_p, c.POINTER(c.c_void_p), c.c_int]
    freemem = h.pq._lib.PQfreemem
    freemem.restype = None
    freemem.argtypes = [c.c_void_p]

    init = observe(h.pq, h.pq.exec_simple(conn, sql))
    h.check(init["status"] == PGRES_COPY_OUT, f"{context}: expected PGRES_COPY_OUT, got {init!r}")
    chunks: list[bytes] = []
    while True:
        buf_ptr = c.c_void_p()
        rc = int(get_copy(conn, c.byref(buf_ptr), 0))
        try:
            if rc > 0:
                h.check(bool(buf_ptr.value), f"{context}: PQgetCopyData NULL buffer")
                chunks.append(c.string_at(buf_ptr.value, rc))
            else:
                h.check(rc == -1, f"{context}: expected COPY EOF -1, got {rc}")
                break
        finally:
            if buf_ptr.value:
                freemem(buf_ptr.value)
    final_results: list[dict[str, Any]] = []
    while True:
        res = h.pq.PQgetResult(conn)
        if not res:
            break
        final_results.append(observe(h.pq, res))
    h.check(len(final_results) == 1, f"{context}: expected 1 final result, got {final_results!r}")
    h.check(
        final_results[0]["status"] == PGRES_COMMAND_OK,
        f"{context}: expected PGRES_COMMAND_OK, got {final_results[0]!r}",
    )
    h.check(h.pg_tx_status(conn) == "I", f"{context}: tx_status={h.pg_tx_status(conn)!r}")
    return chunks, final_results[0]


def run_pg_reference_calibration(
    h: CoexistHarness,
    pg_ref: Any,
    local_simple_t: dict[str, Any],
    local_ext_t: dict[str, Any],
    limit_bytes: int,
) -> dict[str, Any]:
    schema = f"pg20_ref23_{os.getpid()}_{time.time_ns() % 1_000_000_000}"
    cleanup_ok = False
    try:
        h.pg_exec_ok(pg_ref, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        ref_iso = h.pg_exec_ok(pg_ref, "SHOW transaction_isolation")
        h.check(ref_iso["rows_text"] == [["read committed"]], f"pg_ref iso={ref_iso!r}")

        h.pg_exec_ok(pg_ref, f"CREATE SCHEMA {schema}")
        h.pg_exec_ok(pg_ref, f"CREATE TABLE {schema}.t (id INT PRIMARY KEY, v INT)")
        h.pg_exec_ok(pg_ref, f"INSERT INTO {schema}.t VALUES (1, 10)")
        h.pg_exec_ok(
            pg_ref,
            f"CREATE TABLE {schema}.bulk_limit (id INT PRIMARY KEY, payload VARCHAR(64))",
        )
        vals = ", ".join(
            f"({rid}, '{expected_limit_row(rid)[1]}')" for rid in range(1, LIMIT_TOTAL_ROWS + 1)
        )
        h.pg_exec_ok(pg_ref, f"INSERT INTO {schema}.bulk_limit VALUES {vals}")

        ref_simple_t = h.pg_read_ordered_rows(pg_ref, f"{schema}.t")
        h.check(ref_simple_t["rows_text"] == local_simple_t["rows_text"], "pg_ref t rows mismatch")
        for idx, (loc_f, ref_f) in enumerate(zip(local_simple_t["fields"], ref_simple_t["fields"])):
            for key in ("name", "oid", "size", "mod", "format"):
                h.check(
                    loc_f[key] == ref_f[key],
                    f"pg_ref t field[{idx}].{key}: local={loc_f[key]!r} != ref={ref_f[key]!r}",
                )

        ref_ext_t = h.pg_exec_params(
            pg_ref,
            f"SELECT v FROM {schema}.t WHERE id = $1",
            param_types=[OID_INT4],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        h.check(ref_ext_t["status"] == PGRES_TUPLES_OK, f"pg_ref ext failed: {ref_ext_t!r}")
        h.check(ref_ext_t["rows_text"] == local_ext_t["rows_text"], "pg_ref ext rows mismatch")
        ref_ext_fields = pg_field_meta(ref_ext_t)
        loc_ext_fields = pg_field_meta(local_ext_t)
        for key in ("name", "oid", "size", "mod", "format"):
            h.check(
                loc_ext_fields[0][key] == ref_ext_fields[0][key],
                f"pg_ref ext field[0].{key}: local={loc_ext_fields[0][key]!r} != ref={ref_ext_fields[0][key]!r}",
            )

        copy_variants: dict[str, Any] = {}
        for var_name, delta in (("l_minus_1", -1), ("l_exact", 0), ("l_plus_1", 1)):
            _, last_payload = expected_limit_row(LIMIT_TOTAL_ROWS, last_row_delta=delta)
            h.pg_exec_ok(
                pg_ref,
                f"UPDATE {schema}.bulk_limit SET payload = '{last_payload}' WHERE id = {LIMIT_TOTAL_ROWS}",
            )
            chunks, cmd_res = libpq_copy_out_all(
                h, pg_ref, f"COPY {schema}.bulk_limit TO STDOUT", f"pg_ref_{var_name}"
            )
            raw = b"".join(chunks)
            exp_bytes, exp_sha = expected_copy_bytes_and_sha256(last_row_delta=delta)
            h.check(len(chunks) == LIMIT_TOTAL_ROWS, f"pg_ref {var_name} row count={len(chunks)}")
            h.check(
                cmd_res["command"] == f"COPY {LIMIT_TOTAL_ROWS}",
                f"pg_ref {var_name} cmd={cmd_res!r}",
            )
            h.check(
                len(raw) == limit_bytes + delta and len(raw) == exp_bytes,
                f"pg_ref {var_name} bytes={len(raw)} != expected {limit_bytes + delta}",
            )
            obs_sha = hashlib.sha256(raw).hexdigest()
            h.check(obs_sha == exp_sha, f"pg_ref {var_name} sha mismatch")
            copy_variants[var_name] = {
                "rows": len(chunks),
                "payload_bytes": len(raw),
                "command": cmd_res["command"],
                "sha256": obs_sha,
            }

        result = {
            "schema": schema,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "simple_t_fields": ref_simple_t["fields"],
            "extended_t_fields": ref_ext_fields,
            "copy_variants": copy_variants,
            "note": "CopyOutBudget::max_total_output_bytes rejection threshold L is an AsterSQL local Task 18 budget contract; PG reference calibrates text COPY OUT byte payloads (L-1/L/L+1), command tags, and SELECT Simple/Extended metadata.",
        }
    finally:
        try:
            h.pg_exec_ok(pg_ref, f"DROP SCHEMA IF EXISTS {schema} CASCADE")
            chk = h.pg_exec_ok(
                pg_ref,
                f"SELECT schema_name FROM information_schema.schemata WHERE schema_name = '{schema}'",
            )
            h.check(chk["rows_text"] == [], f"pg_ref schema still present: {chk!r}")
            cleanup_ok = True
        except Exception as err:
            h.cleanup_errors.append(f"pg_ref_cleanup({schema}): {redact_text(str(err))}")
    result["cleanup_verified"] = cleanup_ok
    return result


def run_mysql_reference_calibration(
    h: CoexistHarness,
    my_ref: MysqlWireClient,
    local_t_null: dict[str, Any],
    local_t_null_prep: dict[str, Any],
) -> dict[str, Any]:
    suffix = f"{os.getpid()}_{time.time_ns() % 1_000_000_000}"
    ref_d = f"pg20_ref23_d_{suffix}"
    ref_e = f"pg20_ref23_e_{suffix}"
    cleanup_ok = False
    try:
        h.mysql_ok(my_ref, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.mysql_ok(my_ref, "SET autocommit = 1")
        ref_iso = h.mysql_ok(my_ref, "SELECT @@transaction_isolation, @@autocommit")
        h.check(ref_iso["rows"] == [["READ-COMMITTED", "1"]], f"my_ref iso={ref_iso!r}")

        h.mysql_ok(my_ref, f"CREATE DATABASE `{ref_d}`")
        h.mysql_ok(my_ref, f"CREATE DATABASE `{ref_e}`")
        h.mysql_ok(my_ref, f"CREATE TABLE `{ref_d}`.`t` (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref, f"INSERT INTO `{ref_d}`.`t` VALUES (1, 10)")
        h.mysql_ok(
            my_ref,
            f"CREATE TABLE `{ref_d}`.`t_null` (id INT PRIMARY KEY, v INT, note VARCHAR(32))",
        )
        h.mysql_ok(my_ref, f"INSERT INTO `{ref_d}`.`t_null` VALUES (1, 10, NULL)")
        h.mysql_ok(my_ref, f"CREATE TABLE `{ref_e}`.`t` (id INT PRIMARY KEY, v INT)")
        h.mysql_ok(my_ref, f"INSERT INTO `{ref_e}`.`t` VALUES (1, 90)")

        ref_t_null = mysql_read_t_null(
            h, my_ref, my_ref.connection_id, "my_ref_t_null", target_db=ref_d
        )
        ref_t_null_prep = mysql_read_t_null_prepared(
            h, my_ref, my_ref.connection_id, "my_ref_t_null_prepared", target_db=ref_d
        )
        ref_d_t = mysql_read_t(h, my_ref, my_ref.connection_id, ref_d, 10, "my_ref_d_t")
        ref_e_t = mysql_read_t(h, my_ref, my_ref.connection_id, ref_e, 90, "my_ref_e_t")

        h.check(ref_t_null["rows"] == local_t_null["rows"], "my_ref t_null rows mismatch")
        h.check(
            ref_t_null_prep["rows"] == local_t_null_prep["rows"],
            "my_ref t_null prepared rows mismatch",
        )
        col_diffs: list[dict[str, Any]] = []
        for idx, (loc_c, ref_c) in enumerate(zip(local_t_null["columns"], ref_t_null["columns"])):
            h.check(loc_c["name"] == ref_c["name"], f"my_ref col[{idx}] name mismatch")
            h.check(loc_c["org_name"] == ref_c["org_name"], f"my_ref col[{idx}] org_name mismatch")
            h.check(
                loc_c["type_code"] == ref_c["type_code"],
                f"my_ref col[{idx}] type_code: local={loc_c['type_code']} != ref={ref_c['type_code']}",
            )
            h.check(
                loc_c["decimals"] == ref_c["decimals"],
                f"my_ref col[{idx}] decimals: local={loc_c['decimals']} != ref={ref_c['decimals']}",
            )
            for key in ("charset", "length", "flags"):
                if loc_c[key] != ref_c[key]:
                    col_diffs.append(
                        {
                            "column": loc_c["name"],
                            "field": key,
                            "local": loc_c[key],
                            "mysql_ref": ref_c[key],
                        }
                    )

        result = {
            "ref_db_d": ref_d,
            "ref_db_e": ref_e,
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "t_null_rows": ref_t_null["rows"],
            "t_null_columns": ref_t_null["columns"],
            "t_null_prepared_rows": ref_t_null_prep["rows"],
            "t_null_prepared_columns": ref_t_null_prep["columns"],
            "d_t_rows": ref_d_t["rows"],
            "e_t_rows": ref_e_t["rows"],
            "column_def_meta_diffs": col_diffs,
        }
    finally:
        for db_name in (ref_e, ref_d):
            try:
                h.mysql_ok(my_ref, f"DROP DATABASE IF EXISTS `{db_name}`")
                chk = h.mysql_ok(
                    my_ref,
                    f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME = '{db_name}'",
                )
                h.check(chk["rows"] == [], f"my_ref database still present: {db_name}")
            except Exception as err:
                h.cleanup_errors.append(f"my_ref_cleanup({db_name}): {redact_text(str(err))}")
        cleanup_ok = not any("my_ref_cleanup" in e for e in h.cleanup_errors)
    result["cleanup_verified"] = cleanup_ok
    return result


def run_copy_limit_unbarriered_ok(
    h: CoexistHarness,
    version: int,
    label: str,
    expected_total_bytes: int,
    last_row_delta: int = 0,
) -> dict[str, Any]:
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    try:
        wire_configure_rc(h, wire)
        wire.send_msg(b"Q", b"COPY public.bulk_limit TO STDOUT\x00")
        hdr = wire.read_msg()
        h.check(hdr is not None and hdr[0] == b"H", f"{label}: expected H, got {hdr!r}")
        header_info = verify_copy_out_header(h, hdr[1], expected_cols=2)

        rows: list[tuple[int, str]] = []
        payload_bytes = 0
        digest = hashlib.sha256()
        saw_done = False
        cmd_tag = ""
        ready_state = ""
        while True:
            msg = wire.read_msg()
            h.check(msg is not None, f"{label}: unexpected EOF during COPY bulk_limit")
            tag, body = msg
            if tag == b"d":
                payload_bytes += len(body)
                digest.update(body)
                rows.append(parse_copy_text_row(h, body))
            elif tag == b"c":
                saw_done = True
            elif tag == b"C":
                cmd_tag = body.rstrip(b"\x00").decode("utf-8", errors="replace")
            elif tag == b"Z":
                ready_state = body.decode("ascii", errors="replace")
                break
            elif tag == b"E":
                raise AssertionError(
                    f"{label}: unexpected ErrorResponse: {parse_error_fields(body)}"
                )
            else:
                raise AssertionError(f"{label}: unexpected tag {tag!r}")

        exp_bytes, exp_sha = expected_copy_bytes_and_sha256(last_row_delta=last_row_delta)
        h.check(saw_done, f"{label}: missing CopyDone")
        h.check(cmd_tag == f"COPY {LIMIT_TOTAL_ROWS}", f"{label}: cmd_tag={cmd_tag!r}")
        h.check(ready_state == "I", f"{label}: ready_state={ready_state!r}")
        h.check(len(rows) == LIMIT_TOTAL_ROWS, f"{label}: rows={len(rows)}")
        for idx, row in enumerate(rows, start=1):
            h.check(
                row == expected_limit_row(idx, last_row_delta=last_row_delta),
                f"{label}: row #{idx} mismatch: {row!r}",
            )
        h.check(
            payload_bytes == expected_total_bytes and payload_bytes == exp_bytes,
            f"{label}: payload_bytes={payload_bytes} != expected {expected_total_bytes}",
        )
        obs_sha = digest.hexdigest()
        h.check(obs_sha == exp_sha, f"{label}: sha256 mismatch")

        post_msgs, post_tx = wire_simple_query_ok(h, wire, "SELECT v FROM public.t WHERE id = 1")
        h.check(post_tx == "I", f"{label}: post_tx={post_tx!r}")
        post_rows = [parse_data_row(b) for t, b in post_msgs if t == b"D"]
        h.check(post_rows == [[b"10"]], f"{label}: post_rows={post_rows!r}")
        return {
            "protocol": label,
            "header": header_info,
            "rows": len(rows),
            "payload_bytes": payload_bytes,
            "sha256": obs_sha,
            "cmd_tag": cmd_tag,
            "ready_state": ready_state,
            "post_copy_pg_select_v": "10",
        }
    finally:
        h.close_pg_wire(wire, graceful=True)


def run_barriered_limit_round(
    h: CoexistHarness,
    m_conn: MysqlWireClient,
    m_conn_id: int,
    *,
    case_id: str,
    round_tag: str,
    protocol_label: str,
    version: int,
    budget_bytes: int,
    attempted_total_bytes: int,
    prefix_bytes: int,
    last_row_delta: int,
    expect_rejected: bool,
) -> dict[str, Any]:
    """Run one COPY OUT budget boundary round holding the 9-row prefix via AfterRowEmitted(9).

    Proves persistent MySQL connection `M` finishes real reads strictly DURING the active
    pre-last-row window (confirmed by Rust before barrier release), then verifies either
    full success (`L-1` / `L`) or safe frame-boundary rejection (`54000`, zero fake `c`/`C`,
    zero unexpected EOF) and post-round resource reclamation within the frozen deadline.
    """
    m_before_null = mysql_read_t_null(h, m_conn, m_conn_id, f"{round_tag}_before_t_null")
    m_before_d = mysql_read_t(h, m_conn, m_conn_id, h.db_d, 10, f"{round_tag}_before_d")
    m_before_e = mysql_read_t(h, m_conn, m_conn_id, h.db_e, 90, f"{round_tag}_before_e")
    h.record_stage(
        case_id,
        f"{round_tag}_before",
        "dual",
        {
            "protocol": protocol_label,
            "budget_bytes": budget_bytes,
            "attempted_total_bytes": attempted_total_bytes,
            "expect_rejected": expect_rejected,
            "mysql_before_t_null": m_before_null,
            "mysql_before_d_t": m_before_d,
            "mysql_before_e_t": m_before_e,
        },
        capability=CAPABILITY,
    )

    arm_cp = f"arm_limit_barrier_{round_tag}"
    paused_cp = f"limit_prefix_paused_{round_tag}"
    still_paused_cp = f"limit_prefix_still_paused_{round_tag}"
    release_cp = f"release_limit_barrier_{round_tag}"
    reclaim_cp = f"verify_limit_round_reclaimed_{round_tag}"

    h.checkpoint(arm_cp)
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    graceful = False
    try:
        wire_configure_rc(h, wire)
        t_copy_start = time.perf_counter()
        wire.send_msg(b"Q", b"COPY public.bulk_limit TO STDOUT\x00")
        hdr = wire.read_msg()
        h.check(hdr is not None and hdr[0] == b"H", f"{round_tag}: expected H, got {hdr!r}")
        header_info = verify_copy_out_header(h, hdr[1], expected_cols=2)

        prefix_rows: list[tuple[int, str]] = []
        prefix_payload_bytes = 0
        digest = hashlib.sha256()
        for idx in range(1, LIMIT_PREFIX_ROWS + 1):
            msg = wire.read_msg()
            h.check(
                msg is not None and msg[0] == b"d",
                f"{round_tag}: prefix row #{idx} expected CopyData(d), got {msg!r}",
            )
            prefix_payload_bytes += len(msg[1])
            digest.update(msg[1])
            row = parse_copy_text_row(h, msg[1])
            h.check(row == expected_limit_row(idx), f"{round_tag}: prefix row #{idx} mismatch")
            prefix_rows.append(row)
        h.check(
            prefix_payload_bytes == prefix_bytes,
            f"{round_tag}: prefix bytes {prefix_payload_bytes} != expected {prefix_bytes}",
        )

        # Server is now paused inside AfterRowEmitted(9) right before row 10's
        # cumulative budget check (`reserve_output_bytes`).
        pause_window_start_ts = round(time.time(), 6)
        h.checkpoint(paused_cp)
        cp_paused = read_rust_checkpoint(h.evidence_dir, paused_cp)
        h.check(
            cp_paused.get("copy_out", {}).get("active_rows_emitted") == LIMIT_PREFIX_ROWS,
            f"{round_tag}: Rust paused checkpoint rows mismatch: {cp_paused!r}",
        )
        h.check(
            cp_paused.get("copy_out", {}).get("active_output_bytes") == prefix_bytes,
            f"{round_tag}: Rust paused checkpoint output bytes mismatch: {cp_paused!r}",
        )
        h.record_stage(
            case_id,
            f"{round_tag}_paused_before_last_row",
            "pg",
            {
                "protocol": protocol_label,
                "prefix_rows": len(prefix_rows),
                "prefix_bytes": prefix_payload_bytes,
                "rust_cp": cp_paused,
            },
            capability=CAPABILITY,
        )

        # Persistent M serves real reads strictly DURING the active pre-decision window.
        m_during_reads = [
            mysql_read_t_null(h, m_conn, m_conn_id, f"{round_tag}_during_t_null_{i}")
            for i in range(1, 4)
        ]
        m_during_prep = mysql_read_t_null_prepared(
            h, m_conn, m_conn_id, f"{round_tag}_during_t_null_prepared"
        )
        m_during_d = mysql_read_t(h, m_conn, m_conn_id, h.db_d, 10, f"{round_tag}_during_d")
        m_during_e = mysql_read_t(h, m_conn, m_conn_id, h.db_e, 90, f"{round_tag}_during_e")

        # Rust confirms PG is STILL paused at row 9 AFTER M finished all reads.
        h.checkpoint(still_paused_cp)
        pause_window_release_ts = round(time.time(), 6)
        cp_still_paused = read_rust_checkpoint(h.evidence_dir, still_paused_cp)
        h.check(
            cp_still_paused.get("copy_out", {}).get("active_rows_emitted") == LIMIT_PREFIX_ROWS,
            f"{round_tag}: Rust still-paused checkpoint drifted: {cp_still_paused!r}",
        )
        for item in (*m_during_reads, m_during_prep, m_during_d, m_during_e):
            h.check(
                item["start_ts"] >= pause_window_start_ts - 0.05
                and item["end_ts"] <= pause_window_release_ts + 0.05,
                f"{round_tag}: M query {item['phase']} fell outside active window",
            )
        h.record_stage(
            case_id,
            f"{round_tag}_mysql_during_window_verified",
            "mysql",
            {
                "protocol": protocol_label,
                "pause_window_start_ts": pause_window_start_ts,
                "pause_window_release_ts": pause_window_release_ts,
                "mysql_reads": m_during_reads,
                "mysql_prepared": m_during_prep,
                "mysql_d_t": m_during_d,
                "mysql_e_t": m_during_e,
                "rust_still_paused_cp": cp_still_paused,
            },
            capability=CAPABILITY,
        )

        # Release AfterRowEmitted(9) barrier so server performs the row-10 budget decision.
        h.checkpoint(release_cp)

        extra_rows: list[tuple[int, str]] = []
        extra_bytes = 0
        saw_copy_done = False
        saw_cmd_complete = False
        cmd_tag = ""
        errors: list[dict[str, str]] = []
        ready_state: str | None = None
        eof_closed = False
        while True:
            msg = wire.read_msg()
            if msg is None:
                eof_closed = True
                break
            tag, body = msg
            if tag == b"d":
                extra_bytes += len(body)
                digest.update(body)
                extra_rows.append(parse_copy_text_row(h, body))
            elif tag == b"c":
                saw_copy_done = True
            elif tag == b"C":
                saw_cmd_complete = True
                cmd_tag = body.rstrip(b"\x00").decode("utf-8", errors="replace")
            elif tag == b"E":
                errors.append(parse_error_fields(body))
            elif tag == b"Z":
                ready_state = body.decode("ascii", errors="replace")
                break
            else:
                raise AssertionError(f"{round_tag}: unexpected wire tag {tag!r} after release")

        copy_elapsed_ms = round((time.perf_counter() - t_copy_start) * 1000.0, 3)
        total_rows = len(prefix_rows) + len(extra_rows)
        total_bytes = prefix_payload_bytes + extra_bytes
        same_conn_post_v: str | None = None

        if expect_rejected:
            # Must NEVER emit row 10, CopyDone, CommandComplete, or truncated fake success.
            h.check(
                not saw_copy_done,
                f"{round_tag}: fake CopyDone emitted under over-budget rejection",
            )
            h.check(
                not saw_cmd_complete,
                f"{round_tag}: fake CommandComplete emitted under over-budget rejection",
            )
            h.check(
                len(extra_rows) == 0 and total_rows == LIMIT_PREFIX_ROWS,
                f"{round_tag}: over-budget row 10 should not be emitted: extra_rows={len(extra_rows)}",
            )
            h.check(
                total_bytes == prefix_bytes and total_bytes < budget_bytes,
                f"{round_tag}: emitted {total_bytes} bytes not strictly below budget {budget_bytes}",
            )
            h.check(
                len(errors) >= 1,
                f"{round_tag}: expected clean frame-boundary ErrorResponse(54000), got eof_closed={eof_closed}, errors={errors!r}",
            )
            h.check(
                errors[0].get("C") == "54000",
                f"{round_tag}: expected SQLSTATE 54000, got {errors!r}",
            )
            h.check(
                "COPY output exceeds maximum allowed total bytes" in errors[0].get("M", ""),
                f"{round_tag}: unexpected 54000 message: {errors[0]!r}",
            )
            h.check(
                not eof_closed and ready_state == "I",
                f"{round_tag}: expected clean ReadyForQuery(I) after frame-boundary 54000, got ready={ready_state!r} eof={eof_closed}",
            )
            graceful = True
            # Verify the same PG wire connection stays frame-aligned and usable after 54000.
            post_msgs, post_tx = wire_simple_query_ok(
                h, wire, "SELECT v FROM public.t WHERE id = 1"
            )
            h.check(post_tx == "I", f"{round_tag}: post-reject tx_status={post_tx!r}")
            post_rows = [parse_data_row(b) for t, b in post_msgs if t == b"D"]
            h.check(post_rows == [[b"10"]], f"{round_tag}: post-reject select={post_rows!r}")
            same_conn_post_v = "10"
            outcome_summary: dict[str, Any] = {
                "outcome": "rejected",
                "rejection_mode": "error_54000_clean_frame_boundary",
                "rejection_stage": "before_last_row_frame_send",
                "emitted_rows_before_reject": total_rows,
                "emitted_bytes_before_reject": total_bytes,
                "attempted_total_bytes": attempted_total_bytes,
                "budget_bytes": budget_bytes,
                "saw_copy_done": saw_copy_done,
                "saw_cmd_complete": saw_cmd_complete,
                "eof_closed": eof_closed,
                "errors": errors,
                "ready_state": ready_state,
                "same_pg_conn_post_reject_v": same_conn_post_v,
            }
        else:
            exp_bytes, exp_sha = expected_copy_bytes_and_sha256(last_row_delta=last_row_delta)
            h.check(not eof_closed, f"{round_tag}: unexpected EOF in allowed round")
            h.check(not errors, f"{round_tag}: unexpected ErrorResponse in allowed round: {errors!r}")
            h.check(saw_copy_done, f"{round_tag}: missing CopyDone")
            h.check(
                saw_cmd_complete and cmd_tag == f"COPY {LIMIT_TOTAL_ROWS}",
                f"{round_tag}: unexpected cmd_tag={cmd_tag!r}",
            )
            h.check(ready_state == "I", f"{round_tag}: ready_state={ready_state!r}")
            h.check(total_rows == LIMIT_TOTAL_ROWS, f"{round_tag}: total_rows={total_rows}")
            h.check(
                extra_rows == [expected_limit_row(LIMIT_TOTAL_ROWS, last_row_delta=last_row_delta)],
                f"{round_tag}: row 10 mismatch: {extra_rows!r}",
            )
            h.check(
                total_bytes == attempted_total_bytes and total_bytes == exp_bytes,
                f"{round_tag}: total_bytes={total_bytes} != expected {attempted_total_bytes}",
            )
            h.check(
                total_bytes <= budget_bytes,
                f"{round_tag}: allowed total_bytes={total_bytes} > budget {budget_bytes}",
            )
            obs_sha = digest.hexdigest()
            h.check(obs_sha == exp_sha, f"{round_tag}: sha256 mismatch")
            graceful = True
            post_msgs, post_tx = wire_simple_query_ok(
                h, wire, "SELECT v FROM public.t WHERE id = 1"
            )
            h.check(post_tx == "I", f"{round_tag}: post-ok tx_status={post_tx!r}")
            post_rows = [parse_data_row(b) for t, b in post_msgs if t == b"D"]
            h.check(post_rows == [[b"10"]], f"{round_tag}: post-ok select={post_rows!r}")
            same_conn_post_v = "10"
            outcome_summary = {
                "outcome": "succeeded",
                "total_rows": total_rows,
                "payload_bytes": total_bytes,
                "attempted_total_bytes": attempted_total_bytes,
                "budget_bytes": budget_bytes,
                "sha256": obs_sha,
                "cmd_tag": cmd_tag,
                "ready_state": ready_state,
                "same_pg_conn_post_ok_v": same_conn_post_v,
            }
    finally:
        h.close_pg_wire(wire, graceful=graceful)

    # Confirm Rust resource & COPY OUT accounting reclamation within frozen deadline.
    h.checkpoint(reclaim_cp)
    cp_reclaimed = read_rust_checkpoint(h.evidence_dir, reclaim_cp)
    h.check(
        cp_reclaimed.get("copy_out", {}).get("active_sessions") == 0,
        f"{round_tag}: active_sessions not reclaimed: {cp_reclaimed!r}",
    )
    if expect_rejected:
        h.check(
            cp_reclaimed.get("extra", {}).get("rejected_delta", 0) >= 1,
            f"{round_tag}: expected Rust rejected_delta >= 1: {cp_reclaimed!r}",
        )
    else:
        h.check(
            cp_reclaimed.get("extra", {}).get("rejected_delta", -1) == 0,
            f"{round_tag}: expected Rust rejected_delta == 0: {cp_reclaimed!r}",
        )

    m_after_null = mysql_read_t_null(h, m_conn, m_conn_id, f"{round_tag}_after_t_null")
    m_after_d = mysql_read_t(h, m_conn, m_conn_id, h.db_d, 10, f"{round_tag}_after_d")
    m_after_e = mysql_read_t(h, m_conn, m_conn_id, h.db_e, 90, f"{round_tag}_after_e")

    h.record_stage(
        case_id,
        f"{round_tag}_after_reclaimed",
        "dual",
        {
            "protocol": protocol_label,
            "outcome": outcome_summary,
            "mysql_after_t_null": m_after_null,
            "mysql_after_d_t": m_after_d,
            "mysql_after_e_t": m_after_e,
            "rust_reclaimed_cp": cp_reclaimed,
        },
        capability=CAPABILITY,
    )

    return {
        "round_tag": round_tag,
        "protocol": protocol_label,
        "header": header_info,
        "copy_elapsed_ms": copy_elapsed_ms,
        "pause_window_start_ts": pause_window_start_ts,
        "pause_window_release_ts": pause_window_release_ts,
        "decision": outcome_summary,
        "mysql_before_t_null": m_before_null,
        "mysql_before_d_t": m_before_d,
        "mysql_before_e_t": m_before_e,
        "mysql_during_reads": m_during_reads,
        "mysql_during_prepared": m_during_prep,
        "mysql_during_d_t": m_during_d,
        "mysql_during_e_t": m_during_e,
        "mysql_after_t_null": m_after_null,
        "mysql_after_d_t": m_after_d,
        "mysql_after_e_t": m_after_e,
        "rust_checkpoints": {
            "paused": cp_paused,
            "still_paused": cp_still_paused,
            "reclaimed": cp_reclaimed,
        },
    }


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    limit_bytes = int(os.environ.get("PG20_LIMIT_BYTES", "0"))
    prefix_bytes = int(os.environ.get("PG20_LIMIT_PREFIX_BYTES", "0"))

    with CoexistHarness(
        "23-limit", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        h.check(limit_bytes > 0, f"PG20_LIMIT_BYTES must be > 0, got {limit_bytes!r}")
        exp_l_bytes, exp_l_sha = expected_copy_bytes_and_sha256(last_row_delta=0)
        exp_pref = expected_prefix_bytes()
        h.check(
            limit_bytes == exp_l_bytes,
            f"PG20_LIMIT_BYTES={limit_bytes} != computed {exp_l_bytes}",
        )
        h.check(
            prefix_bytes == exp_pref,
            f"PG20_LIMIT_PREFIX_BYTES={prefix_bytes} != computed {exp_pref}",
        )

        # Scope boundary: COPY OUT cumulative output budget cannot be extrapolated
        # to ordinary SELECT queries (tracked separately under upstream Task 18).
        h.unverified.append(
            "ordinary_select_cumulative_output_budget (COPY OUT max_total_output_bytes verified; ordinary SELECT not extrapolated, tracked by upstream Task 18)"
        )

        pg_ref = h.open_pg_reference()
        my_ref = h.open_mysql_reference()

        # Persistent MySQL connection M held across all budget rounds.
        m_conn = h.open_mysql(db_d)
        m_conn_id = m_conn.connection_id
        pg_init = h.open_pg(db_d)
        h.configure_rc_isolation(pg_init, m_conn)

        pg_ctx = h.capture_pg_session_context(pg_init)
        my_ctx = h.capture_mysql_session_context(m_conn)
        h.check(pg_ctx["current_database"] == db_d, f"pg current_database={pg_ctx!r}")
        h.check(pg_ctx["current_schema"] == "public", f"pg current_schema={pg_ctx!r}")
        h.check(pg_ctx["transaction_isolation"] == "read committed", f"pg iso={pg_ctx!r}")
        h.check(my_ctx["transaction_isolation"] == "READ-COMMITTED", f"my iso={my_ctx!r}")
        h.check(my_ctx["autocommit"] == "1", f"my autocommit={my_ctx!r}")

        local_simple_t = h.pg_read_ordered_rows(pg_init, "public.t")
        h.check(local_simple_t["rows_text"] == [["1", "10"]], f"local_simple_t={local_simple_t!r}")
        local_ext_t = h.pg_exec_params(
            pg_init,
            "SELECT v FROM public.t WHERE id = $1",
            param_types=[OID_INT4],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        h.check(local_ext_t["status"] == PGRES_TUPLES_OK, f"local_ext_t={local_ext_t!r}")
        h.check(local_ext_t["rows_text"] == [["10"]], f"local_ext_t={local_ext_t!r}")

        prep_res = h.pg_prepare(
            pg_init, "t23_init_stmt", "SELECT v FROM public.t WHERE id = $1", [OID_INT4]
        )
        h.check(prep_res["status"] == PGRES_COMMAND_OK, f"pg_prepare={prep_res!r}")
        desc_res = h.pg_describe_prepared(pg_init, "t23_init_stmt")
        h.check(desc_res["status"] == PGRES_COMMAND_OK, f"pg_describe_prepared={desc_res!r}")
        exec_prep_res = h.pg_exec_prepared(pg_init, "t23_init_stmt", ["1"], [0], 0)
        h.check(exec_prep_res["status"] == PGRES_TUPLES_OK, f"pg_exec_prepared={exec_prep_res!r}")
        h.check(exec_prep_res["rows_text"] == [["10"]], f"exec_prep_res={exec_prep_res!r}")
        h.close_pg(pg_init)

        m_base_null = mysql_read_t_null(h, m_conn, m_conn_id, "baseline")
        m_base_prep = mysql_read_t_null_prepared(h, m_conn, m_conn_id, "baseline_prepared")
        m_base_d = mysql_read_t(h, m_conn, m_conn_id, db_d, 10, "baseline_d")
        m_base_e = mysql_read_t(h, m_conn, m_conn_id, db_e, 90, "baseline_e")

        pg_ref_report: dict[str, Any] = {}
        my_ref_report: dict[str, Any] = {}
        pg_replayed = False
        pg_exact = False
        my_replayed = False
        if pg_ref is not None:
            pg_ref_report = run_pg_reference_calibration(
                h, pg_ref, local_simple_t, local_ext_t, limit_bytes
            )
            pg_replayed = True
        if my_ref is not None:
            my_ref_report = run_mysql_reference_calibration(h, my_ref, m_base_null, m_base_prep)
            my_replayed = True

        business_case_ids = [
            "limit_control_vary_budget_3.0",
            "limit_control_vary_budget_3.2",
            "limit_fixed_l_minus_1_3.0",
            "limit_fixed_l_minus_1_3.2",
            "limit_fixed_l_exact_3.0",
            "limit_fixed_l_exact_3.2",
            "limit_fixed_l_plus_1_3.0",
            "limit_fixed_l_plus_1_3.2",
            "limit_post_restore_recovery_3.0",
            "limit_post_restore_recovery_3.2",
        ]
        if pg_replayed:
            pg_exact_flags = [h.mark_pg_reference_replayed(cid) for cid in business_case_ids]
            pg_exact = all(pg_exact_flags)
        if my_replayed:
            for cid in business_case_ids:
                h.mark_mysql_reference_replayed(cid)

        ref_replayed = pg_replayed and my_replayed
        exact_ref_replayed = pg_exact and my_replayed

        h.record_case(
            "limit_baseline_dual_entry",
            {
                "frozen_spec": {
                    "policy_version": POLICY_VERSION,
                    "limit_bytes_L": limit_bytes,
                    "prefix_rows": LIMIT_PREFIX_ROWS,
                    "prefix_bytes": prefix_bytes,
                    "reclaim_deadline_ms": RECLAIM_DEADLINE_MS,
                    "default_max_total_output_bytes": DEFAULT_MAX_TOTAL_OUTPUT_BYTES,
                    "max_buffered_bytes": MAX_BUFFERED_BYTES,
                    "baseline_bulk_limit_sha256": exp_l_sha,
                },
                "pg_session_context": pg_ctx,
                "mysql_session_context": my_ctx,
                "pg_simple_t": local_simple_t,
                "pg_extended_t_fields": pg_field_meta(local_ext_t),
                "pg_prepared_describe_fields": pg_field_meta(desc_res),
                "pg_prepared_exec_rows": exec_prep_res["rows_text"],
                "mysql_t_null": m_base_null,
                "mysql_t_null_prepared": m_base_prep,
                "mysql_d_t": m_base_d,
                "mysql_e_t": m_base_e,
                "pg_reference_calibration": pg_ref_report,
                "mysql_reference_calibration": my_ref_report,
            },
            category="setup",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=ref_replayed,
            exact_reference_replayed=exact_ref_replayed,
        )

        proto_pairs = (("3.0", PROTOCOL_VERSION_30), ("3.2", PROTOCOL_VERSION_32))

        # =====================================================================
        # Group 1 (Original control): fixed payload L, varying budget (L+1, L, L-1)
        # with AfterRowEmitted(9) barrier so M reads strictly DURING each active window.
        # =====================================================================
        control_results: dict[str, dict[str, Any]] = {"3.0": {}, "3.2": {}}
        for budget_cp, sub_key, budget_val, expect_rej in (
            ("budget_under", "under", limit_bytes + 1, False),
            ("budget_exact", "exact", limit_bytes, False),
            ("budget_over", "over", limit_bytes - 1, True),
        ):
            h.checkpoint(budget_cp)
            for label, version in proto_pairs:
                cid = f"limit_control_vary_budget_{label}"
                control_results[label][sub_key] = run_barriered_limit_round(
                    h,
                    m_conn,
                    m_conn_id,
                    case_id=cid,
                    round_tag=f"ctrl_{sub_key}_{label}",
                    protocol_label=label,
                    version=version,
                    budget_bytes=budget_val,
                    attempted_total_bytes=limit_bytes,
                    prefix_bytes=prefix_bytes,
                    last_row_delta=0,
                    expect_rejected=expect_rej,
                )

        h.checkpoint("budget_restore")
        cp_ctrl_restore = read_rust_checkpoint(h.evidence_dir, "budget_restore")
        for label, _ in proto_pairs:
            h.record_case(
                f"limit_control_vary_budget_{label}",
                {
                    "mechanism": "original_control_varying_budget_fixed_payload_L",
                    "protocol": label,
                    "limit_bytes_L": limit_bytes,
                    "under_budget_L_plus_1": control_results[label]["under"],
                    "exact_budget_L": control_results[label]["exact"],
                    "over_budget_L_minus_1": control_results[label]["over"],
                    "rust_restore_cp": cp_ctrl_restore,
                },
                category="business",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=True,
                reference_replayed=ref_replayed,
                exact_reference_replayed=exact_ref_replayed,
            )

        # =====================================================================
        # Group 2 (Fixed budget L): max_total_output_bytes strictly fixed at L,
        # adjusting ONLY row id=10 by -1 / 0 / +1 bytes to construct L-1, L, L+1.
        # Every round holds the 9-row prefix via AfterRowEmitted(9) while M reads.
        # =====================================================================
        try:
            h.checkpoint("budget_fixed_l_install")
            cp_fixed_l_install = read_rust_checkpoint(h.evidence_dir, "budget_fixed_l_install")
            h.check(
                cp_fixed_l_install.get("extra", {}).get("fixed_limit_bytes_L") == limit_bytes,
                f"budget_fixed_l_install mismatch: {cp_fixed_l_install!r}",
            )

            for var_name, delta, expect_rej in (
                ("l_minus_1", -1, False),
                ("l_exact", 0, False),
                ("l_plus_1", 1, True),
            ):
                last_payload = set_bulk_limit_last_row(h, delta)
                attempted_bytes = limit_bytes + delta
                for label, version in proto_pairs:
                    cid = f"limit_fixed_{var_name}_{label}"
                    round_res = run_barriered_limit_round(
                        h,
                        m_conn,
                        m_conn_id,
                        case_id=cid,
                        round_tag=f"fixed_{var_name}_{label}",
                        protocol_label=label,
                        version=version,
                        budget_bytes=limit_bytes,
                        attempted_total_bytes=attempted_bytes,
                        prefix_bytes=prefix_bytes,
                        last_row_delta=delta,
                        expect_rejected=expect_rej,
                    )
                    h.record_case(
                        cid,
                        {
                            "mechanism": "fixed_budget_L_last_row_boundary",
                            "protocol": label,
                            "variant": var_name,
                            "fixed_budget_L": limit_bytes,
                            "last_row_delta": delta,
                            "last_row_payload": last_payload,
                            "attempted_total_bytes": attempted_bytes,
                            "expect_rejected": expect_rej,
                            "rust_fixed_l_install_cp": cp_fixed_l_install,
                            "round": round_res,
                        },
                        category="business",
                        capability=CAPABILITY,
                        dialect="dual",
                        local_passed=True,
                        reference_replayed=ref_replayed,
                        exact_reference_replayed=exact_ref_replayed,
                    )

            # =====================================================================
            # Group 3 (Quota release recovery): release fixed budget L -> the EXACT
            # same L+1 payload (still in bulk_limit) now succeeds, then restore row 10
            # back to L and verify COPY + libpq Simple/Extended/Prepared + M succeed.
            # =====================================================================
            h.checkpoint("budget_restore")
            cp_final_restore = read_rust_checkpoint(h.evidence_dir, "budget_restore")

            l_plus_1_after_restore: dict[str, dict[str, Any]] = {}
            for label, version in proto_pairs:
                l_plus_1_after_restore[label] = run_copy_limit_unbarriered_ok(
                    h,
                    version,
                    f"post_restore_l_plus_1_{label}",
                    expected_total_bytes=limit_bytes + 1,
                    last_row_delta=1,
                )

            # Restore row 10 back to baseline L payload before final COPY & cleanup.
            set_bulk_limit_last_row(h, 0)
            l_exact_after_restore: dict[str, dict[str, Any]] = {}
            for label, version in proto_pairs:
                l_exact_after_restore[label] = run_copy_limit_unbarriered_ok(
                    h,
                    version,
                    f"post_restore_l_exact_{label}",
                    expected_total_bytes=limit_bytes,
                    last_row_delta=0,
                )
                m_rec_null = mysql_read_t_null(
                    h, m_conn, m_conn_id, f"post_restore_t_null_{label}"
                )
                m_rec_prep = mysql_read_t_null_prepared(
                    h, m_conn, m_conn_id, f"post_restore_t_null_prep_{label}"
                )
                m_rec_d = mysql_read_t(h, m_conn, m_conn_id, db_d, 10, f"post_restore_d_{label}")
                m_rec_e = mysql_read_t(h, m_conn, m_conn_id, db_e, 90, f"post_restore_e_{label}")
                h.record_case(
                    f"limit_post_restore_recovery_{label}",
                    {
                        "mechanism": "quota_release_post_restore_recovery",
                        "protocol": label,
                        "limit_bytes_L": limit_bytes,
                        "rust_restore_cp": cp_final_restore,
                        "previously_rejected_l_plus_1_now_ok": l_plus_1_after_restore[label],
                        "restored_l_exact_ok": l_exact_after_restore[label],
                        "mysql_t_null": m_rec_null,
                        "mysql_t_null_prepared": m_rec_prep,
                        "mysql_d_t": m_rec_d,
                        "mysql_e_t": m_rec_e,
                    },
                    category="business",
                    capability=CAPABILITY,
                    dialect="dual",
                    local_passed=True,
                    reference_replayed=ref_replayed,
                    exact_reference_replayed=exact_ref_replayed,
                )
        finally:
            # Ensure row 10 is restored to baseline L even if an intermediate check failed.
            try:
                set_bulk_limit_last_row(h, 0)
            except Exception as err:
                h.cleanup_errors.append(f"restore_bulk_limit_row10: {redact_text(str(err))}")

        # Final dual-entry health verification across libpq modes & persistent M.
        r4_libpq: list[dict[str, Any]] = []
        for mode_label, extra in h.protocol_modes():
            pg_rec = h.open_pg(db_d, extra_params=extra)
            try:
                h.pg_exec_ok(pg_rec, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                s_res = h.pg_read_ordered_rows(pg_rec, "public.t")
                h.check(s_res["rows_text"] == [["1", "10"]], f"{mode_label}: simple={s_res!r}")
                e_res = h.pg_exec_params(
                    pg_rec,
                    "SELECT v FROM public.t WHERE id = $1",
                    param_types=[OID_INT4],
                    param_values=["1"],
                    param_formats=[0],
                    result_format=0,
                )
                h.check(e_res["rows_text"] == [["10"]], f"{mode_label}: ext={e_res!r}")
                stmt_name = f"t23_final_{mode_label.replace('.', '_')}"
                p_res = h.pg_prepare(
                    pg_rec, stmt_name, "SELECT v FROM public.t WHERE id = $1", [OID_INT4]
                )
                h.check(p_res["status"] == PGRES_COMMAND_OK, f"{mode_label}: prepare={p_res!r}")
                d_res = h.pg_describe_prepared(pg_rec, stmt_name)
                h.check(d_res["status"] == PGRES_COMMAND_OK, f"{mode_label}: describe={d_res!r}")
                ep_res = h.pg_exec_prepared(pg_rec, stmt_name, ["1"], [0], 0)
                h.check(ep_res["rows_text"] == [["10"]], f"{mode_label}: exec_prep={ep_res!r}")
                h.check(h.pg_tx_status(pg_rec) == "I", f"{mode_label}: tx!=I")
                r4_libpq.append(
                    {
                        "mode": mode_label,
                        "protocol_version": h.pq.protocol_version(pg_rec),
                        "simple_rows": s_res["rows_text"],
                        "simple_fields": s_res["fields"],
                        "extended_rows": e_res["rows_text"],
                        "extended_fields": pg_field_meta(e_res),
                        "prepared_rows": ep_res["rows_text"],
                        "prepared_describe_fields": pg_field_meta(d_res),
                    }
                )
            finally:
                h.close_pg(pg_rec)

        m_final_null = mysql_read_t_null(h, m_conn, m_conn_id, "final_t_null")
        m_final_prep = mysql_read_t_null_prepared(h, m_conn, m_conn_id, "final_t_null_prepared")
        m_final_d = mysql_read_t(h, m_conn, m_conn_id, db_d, 10, "final_d")
        m_final_e = mysql_read_t(h, m_conn, m_conn_id, db_e, 90, "final_e")
        h.check(m_conn.connection_id == m_conn_id, "persistent M connection_id drifted at end")
        h.check(m_conn.ping()["ok"], "persistent MySQL M ping failed after budget restore")

        # Independent post-run state check before marking cleanup_verified.
        ind_m = h.open_mysql(db_d)
        try:
            ind_d = h.mysql_read_ordered_rows(ind_m, db_d, "t")
            ind_e = h.mysql_read_ordered_rows(ind_m, db_e, "t")
            ind_null = h.mysql_ok(ind_m, f"SELECT id, v, note FROM `{db_d}`.`t_null` ORDER BY id")
            ind_row10 = h.mysql_ok(
                ind_m,
                f"SELECT id, payload FROM `{db_d}`.`bulk_limit` WHERE id = {LIMIT_TOTAL_ROWS}",
            )
            h.check(ind_d["rows"] == [["1", "10"]], f"independent D.t={ind_d!r}")
            h.check(ind_e["rows"] == [["1", "90"]], f"independent E.t={ind_e!r}")
            h.check(ind_null["rows"] == [["1", "10", None]], f"independent D.t_null={ind_null!r}")
            h.check(
                ind_row10["rows"] == [[str(LIMIT_TOTAL_ROWS), expected_limit_row(LIMIT_TOTAL_ROWS)[1]]],
                f"independent bulk_limit row 10 not restored: {ind_row10!r}",
            )
        finally:
            h.close_mysql(ind_m)

        h.record_case(
            "limit_final_health",
            {
                "pg_libpq_modes": r4_libpq,
                "persistent_mysql_connection_id": m_conn_id,
                "mysql_t_null": m_final_null,
                "mysql_t_null_prepared": m_final_prep,
                "mysql_d_t": m_final_d,
                "mysql_e_t": m_final_e,
                "independent_state_check": {
                    "d_t": [["1", "10"]],
                    "e_t": [["1", "90"]],
                    "d_t_null": [["1", "10", None]],
                    "bulk_limit_row10_restored": True,
                },
            },
            category="health",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=ref_replayed,
            exact_reference_replayed=exact_ref_replayed,
        )
        if not h.cleanup_errors:
            h.mark_cleanup_verified()


if __name__ == "__main__":
    main()
