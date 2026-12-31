# Copyright 2026 AsterSQL.
"""Task 22: Dual-entry coexistence acceptance under slow PG COPY OUT read.

Exercises:
1. Normal COPY OUT control (`bulk_slow`, 320 rows) across PG wire 3.0 & 3.2.
2. Deterministic COPY OUT pause/resume barrier (`bulk_slow`, 320 rows, 16-row
   batch, `CopyOutBarrierPoint::AfterRowEmitted { after_rows: 20 }`) across PG
   wire 3.0 & 3.2, explicitly labeled as deterministic pause coverage (NOT real
   OS backpressure).
3. Real OS kernel TCP send-buffer blocked-send slow-read (`bulk_slow_os`,
   96 x 32 KiB ~3 MiB, `SO_SNDBUF`/`SO_RCVBUF` = 16 KiB, NO synthetic pause
   hook) consuming Task 18 frozen parameters (`PG_FROZEN_COPY_OUT_BUDGET_SPEC`:
   `blocked_send_observation_threshold_ms=50`, `pause_resume_hold_ms=250`,
   `slow_read_rate_bytes_per_sec=512 KiB/s`, `resource_reclaim_deadline_ms=5000`)
   across PG wire 3.0 & 3.2.
4. Persistent single MySQL connection `M` executing 3 `COM_QUERY` reads +
   1 `COM_STMT_EXECUTE` prepared read on `D.t_null` `(1, 10, NULL)` plus `D.t`
   `(1, 10)` and `E.t` `(1, 90)` before, DURING the active pause / real OS
   blocked-send window (proven via pre-release/pre-resume Rust checkpoints), and
   after resume, capturing timestamps, elapsed ms, connection ID, error count,
   and full ColumnDefinition41 metadata.
5. Isolated PostgreSQL 18 and MySQL 8 reference differential replay with
   dedicated temporary objects and verified cleanup.
"""
from __future__ import annotations

import ctypes as c
import hashlib
import json
import os
import socket
import struct
import sys
import time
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

SLOW_TOTAL_ROWS = 320
SLOW_BATCH_ROWS = 16
SLOW_PAUSE_AFTER_ROWS = 20
SLOW_PAYLOAD_SUFFIX = "x" * 200

OS_SLOW_TOTAL_ROWS = 96
OS_SLOW_PAYLOAD_BYTES = 32 * 1024
OS_SLOW_PREFIX_ROWS = 3

POLICY_VERSION = os.environ.get("PG20_SLOW_POLICY_VERSION", "pg18-lifecycle-task36-v1")
SLOW_RATE_BPS = int(os.environ.get("PG20_SLOW_RATE_BPS", str(512 * 1024)))
PAUSE_HOLD_MS = int(os.environ.get("PG20_SLOW_PAUSE_HOLD_MS", "250"))
BLOCKED_THRESHOLD_MS = int(os.environ.get("PG20_SLOW_BLOCKED_THRESHOLD_MS", "50"))
RECLAIM_DEADLINE_MS = int(os.environ.get("PG20_SLOW_RECLAIM_DEADLINE_MS", "5000"))
MAX_BUFFERED_BYTES = int(os.environ.get("PG20_SLOW_MAX_BUFFERED_BYTES", str(8 * 1024 * 1024)))
MAX_CONCURRENT = int(os.environ.get("PG20_SLOW_MAX_CONCURRENT", "16"))
WRITE_STALL_TIMEOUT_MS = int(os.environ.get("PG20_SLOW_WRITE_STALL_TIMEOUT_MS", "10000"))
TOTAL_DURATION_MS = int(os.environ.get("PG20_SLOW_TOTAL_DURATION_MS", "300000"))
TUNED_SOCK_BUF = int(os.environ.get("PG20_SLOW_TUNED_SOCK_BUF", str(16 * 1024)))

CAPABILITY = "WIRE-LIFECYCLE+DIALECT-IDENTITY-COEXIST"
_MYSQL_STR_TYPES = {MYSQL_TYPE_VARCHAR, MYSQL_TYPE_VAR_STRING, MYSQL_TYPE_STRING}


class TunedRawPgWire(RawPgWire):
    """RawPgWire that sets SO_RCVBUF before TCP connect() so kernel autotuning stays bounded."""

    def __init__(self, host: str, port: int, rcvbuf_bytes: int, timeout: float = 15.0) -> None:
        self.host = host
        self.port = int(port)
        self.timeout = float(timeout)
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf_bytes)
        sock.connect((self.host, self.port))
        self.sock = sock


def open_tuned_pg_wire(
    h: CoexistHarness, dbname: str, version: int, rcvbuf_bytes: int
) -> TunedRawPgWire:
    wire = TunedRawPgWire("127.0.0.1", h.pg_port, rcvbuf_bytes=rcvbuf_bytes, timeout=15.0)
    wire.send_startup(version, [("user", "root"), ("database", dbname)])
    msgs = wire.read_until_ready()
    h.check(bool(msgs) and msgs[-1] == (b"Z", b"I"), f"tuned raw PG startup failed: {msgs!r}")
    h._raw_wires.append(wire)
    return wire


def expected_slow_row(row_id: int) -> tuple[int, str]:
    return (row_id, f"row_{row_id:04d}_{SLOW_PAYLOAD_SUFFIX}")


def expected_os_slow_row(row_id: int) -> tuple[int, str]:
    ch = chr(ord("a") + (row_id % 26))
    prefix = f"os_{row_id:04d}_"
    payload = (prefix + ch * (OS_SLOW_PAYLOAD_BYTES - len(prefix)))[:OS_SLOW_PAYLOAD_BYTES]
    return (row_id, payload)


def expected_bulk_slow_sha256() -> str:
    digest = hashlib.sha256()
    for row_id in range(1, SLOW_TOTAL_ROWS + 1):
        rid, payload = expected_slow_row(row_id)
        digest.update(f"{rid}\t{payload}\n".encode("utf-8"))
    return digest.hexdigest()


def expected_bulk_slow_os_sha256() -> str:
    digest = hashlib.sha256()
    for row_id in range(1, OS_SLOW_TOTAL_ROWS + 1):
        rid, payload = expected_os_slow_row(row_id)
        digest.update(f"{rid}\t{payload}\n".encode("utf-8"))
    return digest.hexdigest()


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
    h.check(text.endswith("\n"), f"COPY text row missing trailing LF: {text[:80]!r}")
    line = text[:-1]
    parts = line.split("\t")
    h.check(len(parts) == 2, f"expected 2 COPY columns, got {len(parts)}: {line[:80]!r}")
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
    h.check([col["name"] for col in columns] == ["id", "v", "note"], f"{context}: {columns!r}")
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


def verify_ordered_rows(
    h: CoexistHarness,
    rows: list[tuple[int, str]],
    total_rows: int,
    expected_fn: Any,
    context: str,
) -> str:
    h.check(
        len(rows) == total_rows,
        f"{context}: expected {total_rows} rows, got {len(rows)}",
    )
    seen_ids: set[int] = set()
    digest = hashlib.sha256()
    for idx, (row_id, payload) in enumerate(rows, start=1):
        exp_id, exp_payload = expected_fn(idx)
        h.check(row_id == exp_id, f"{context}: row #{idx} id={row_id} != {exp_id}")
        h.check(payload == exp_payload, f"{context}: row #{idx} payload mismatch")
        h.check(row_id not in seen_ids, f"{context}: duplicate row_id={row_id}")
        seen_ids.add(row_id)
        digest.update(f"{row_id}\t{payload}\n".encode("utf-8"))
    return digest.hexdigest()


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
    bulk_slow_sha: str,
    bulk_slow_os_sha: str,
) -> dict[str, Any]:
    schema = f"pg20_ref22_{os.getpid()}_{time.time_ns() % 1_000_000_000}"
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
            f"CREATE TABLE {schema}.bulk_slow (id INT PRIMARY KEY, payload VARCHAR(512))",
        )
        for start_id in range(1, SLOW_TOTAL_ROWS + 1, 32):
            end_id = min(start_id + 31, SLOW_TOTAL_ROWS)
            vals = ", ".join(
                f"({rid}, '{expected_slow_row(rid)[1]}')" for rid in range(start_id, end_id + 1)
            )
            h.pg_exec_ok(pg_ref, f"INSERT INTO {schema}.bulk_slow VALUES {vals}")
        h.pg_exec_ok(
            pg_ref,
            f"CREATE TABLE {schema}.bulk_slow_os (id INT PRIMARY KEY, payload TEXT)",
        )
        for start_id in range(1, OS_SLOW_TOTAL_ROWS + 1, 16):
            end_id = min(start_id + 15, OS_SLOW_TOTAL_ROWS)
            vals = ", ".join(
                f"({rid}, '{expected_os_slow_row(rid)[1]}')"
                for rid in range(start_id, end_id + 1)
            )
            h.pg_exec_ok(pg_ref, f"INSERT INTO {schema}.bulk_slow_os VALUES {vals}")

        ref_simple_t = h.pg_read_ordered_rows(pg_ref, f"{schema}.t")
        h.check(ref_simple_t["rows_text"] == local_simple_t["rows_text"], "pg_ref t rows mismatch")
        for idx, (loc_f, ref_f) in enumerate(
            zip(local_simple_t["fields"], ref_simple_t["fields"])
        ):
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

        ref_slow_chunks, ref_slow_res = libpq_copy_out_all(
            h, pg_ref, f"COPY {schema}.bulk_slow TO STDOUT", "pg_ref_bulk_slow"
        )
        h.check(len(ref_slow_chunks) == SLOW_TOTAL_ROWS, f"pg_ref slow count={len(ref_slow_chunks)}")
        h.check(ref_slow_res["command"] == f"COPY {SLOW_TOTAL_ROWS}", f"pg_ref slow tag={ref_slow_res!r}")
        ref_slow_sha = hashlib.sha256(b"".join(ref_slow_chunks)).hexdigest()
        h.check(ref_slow_sha == bulk_slow_sha, f"pg_ref slow sha {ref_slow_sha} != {bulk_slow_sha}")

        ref_os_chunks, ref_os_res = libpq_copy_out_all(
            h, pg_ref, f"COPY {schema}.bulk_slow_os TO STDOUT", "pg_ref_bulk_slow_os"
        )
        h.check(len(ref_os_chunks) == OS_SLOW_TOTAL_ROWS, f"pg_ref os count={len(ref_os_chunks)}")
        h.check(ref_os_res["command"] == f"COPY {OS_SLOW_TOTAL_ROWS}", f"pg_ref os tag={ref_os_res!r}")
        ref_os_sha = hashlib.sha256(b"".join(ref_os_chunks)).hexdigest()
        h.check(
            ref_os_sha == bulk_slow_os_sha,
            f"pg_ref os sha {ref_os_sha} != {bulk_slow_os_sha}",
        )

        result = {
            "schema": schema,
            "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
            "simple_t_fields": ref_simple_t["fields"],
            "extended_t_fields": ref_ext_fields,
            "bulk_slow_rows": len(ref_slow_chunks),
            "bulk_slow_command": ref_slow_res["command"],
            "bulk_slow_sha256": ref_slow_sha,
            "bulk_slow_os_rows": len(ref_os_chunks),
            "bulk_slow_os_command": ref_os_res["command"],
            "bulk_slow_os_sha256": ref_os_sha,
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
    ref_d = f"pg20_ref22_d_{suffix}"
    ref_e = f"pg20_ref22_e_{suffix}"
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
            h.check(
                loc_c["org_name"] == ref_c["org_name"], f"my_ref col[{idx}] org_name mismatch"
            )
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


def run_protocol_round(
    h: CoexistHarness,
    m_conn: MysqlWireClient,
    m_conn_id: int,
    label: str,
    version: int,
    bulk_slow_sha: str,
    bulk_slow_os_sha: str,
    ref_flags: dict[str, bool],
) -> None:
    ref_replayed = ref_flags["pg_replayed"] and ref_flags["mysql_replayed"]
    exact_ref_replayed = ref_flags["pg_exact"] and ref_flags["mysql_replayed"]

    # =========================================================================
    # 1. Normal control (`bulk_slow`, 320 rows, NO pause) &
    # 2. Deterministic pause/resume barrier (`bulk_slow`, 320 rows, 16-row
    #    batch, AfterRowEmitted(20)).
    # =========================================================================
    wire = h.open_pg_wire(dbname=h.db_d, version=version)
    try:
        wire_configure_rc(h, wire)

        # --- 1. Normal control ---
        ctrl_case = f"slow_normal_control_{label}"
        m_before_ctrl = mysql_read_t_null(h, m_conn, m_conn_id, f"before_normal_control_{label}")
        h.record_stage(
            ctrl_case,
            "before",
            "dual",
            {"protocol": label, "mysql_before": m_before_ctrl},
            capability=CAPABILITY,
        )
        t_ctrl = time.perf_counter()
        wire.send_msg(b"Q", b"COPY public.bulk_slow TO STDOUT\x00")
        first = wire.read_msg()
        h.check(first is not None and first[0] == b"H", f"{label}: expected H, got {first!r}")
        ctrl_header = verify_copy_out_header(h, first[1], expected_cols=2)

        ctrl_rows: list[tuple[int, str]] = []
        ctrl_m_mid: dict[str, Any] | None = None
        saw_done = False
        cmd_tag = ""
        ready_state = ""
        while True:
            msg = wire.read_msg()
            h.check(msg is not None, f"{label}: unexpected EOF during normal COPY control")
            tag, body = msg
            if tag == b"d":
                ctrl_rows.append(parse_copy_text_row(h, body))
                if len(ctrl_rows) == 160:
                    ctrl_m_mid = mysql_read_t_null(
                        h, m_conn, m_conn_id, f"during_normal_control_{label}"
                    )
            elif tag == b"c":
                saw_done = True
            elif tag == b"C":
                cmd_tag = body.rstrip(b"\x00").decode("utf-8", errors="replace")
            elif tag == b"Z":
                ready_state = body.decode("ascii", errors="replace")
                break
            elif tag == b"E":
                raise AssertionError(
                    f"{label}: unexpected ErrorResponse in normal control: {parse_error_fields(body)}"
                )
            else:
                raise AssertionError(f"{label}: unexpected tag {tag!r} in normal control")

        ctrl_elapsed_ms = round((time.perf_counter() - t_ctrl) * 1000.0, 3)
        h.check(saw_done, f"{label}: missing CopyDone in normal control")
        h.check(cmd_tag == f"COPY {SLOW_TOTAL_ROWS}", f"{label}: cmd_tag={cmd_tag!r}")
        h.check(ready_state == "I", f"{label}: ready_state={ready_state!r}")
        ctrl_sha = verify_ordered_rows(
            h, ctrl_rows, SLOW_TOTAL_ROWS, expected_slow_row, f"normal_control_{label}"
        )
        h.check(ctrl_sha == bulk_slow_sha, f"{label}: ctrl sha mismatch")
        h.check(ctrl_m_mid is not None, f"{label}: missing mid-stream MySQL read")
        m_after_ctrl = mysql_read_t_null(h, m_conn, m_conn_id, f"after_normal_control_{label}")
        m_after_ctrl_d = mysql_read_t(h, m_conn, m_conn_id, h.db_d, 10, f"after_ctrl_d_{label}")
        m_after_ctrl_e = mysql_read_t(h, m_conn, m_conn_id, h.db_e, 90, f"after_ctrl_e_{label}")

        h.record_stage(
            ctrl_case,
            "after_recovery",
            "dual",
            {
                "protocol": label,
                "cmd_tag": cmd_tag,
                "ready_state": ready_state,
                "sha256": ctrl_sha,
                "mysql_after_t_null": m_after_ctrl,
                "mysql_after_d_t": m_after_ctrl_d,
                "mysql_after_e_t": m_after_ctrl_e,
            },
            capability=CAPABILITY,
        )
        h.record_case(
            ctrl_case,
            {
                "mechanism": "normal_copy_out_control",
                "proves_real_os_backpressure": False,
                "protocol": label,
                "header": ctrl_header,
                "rows_received": len(ctrl_rows),
                "sha256": ctrl_sha,
                "cmd_tag": cmd_tag,
                "ready_state": ready_state,
                "copy_elapsed_ms": ctrl_elapsed_ms,
                "mysql_before": m_before_ctrl,
                "mysql_mid": ctrl_m_mid,
                "mysql_after": m_after_ctrl,
                "mysql_after_d_t": m_after_ctrl_d,
                "mysql_after_e_t": m_after_ctrl_e,
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=ref_replayed,
            exact_reference_replayed=exact_ref_replayed,
        )

        # --- 2. Deterministic server-side COPY OUT pause/resume barrier ---
        pause_case = f"slow_paused_resume_{label}"
        m_before_pause = mysql_read_t_null(
            h, m_conn, m_conn_id, f"before_slow_barrier_{label}"
        )
        m_before_pause_d = mysql_read_t(
            h, m_conn, m_conn_id, h.db_d, 10, f"before_slow_barrier_d_{label}"
        )
        m_before_pause_e = mysql_read_t(
            h, m_conn, m_conn_id, h.db_e, 90, f"before_slow_barrier_e_{label}"
        )
        h.record_stage(
            pause_case,
            "before",
            "dual",
            {
                "protocol": label,
                "max_batch_rows": SLOW_BATCH_ROWS,
                "pause_after_rows": SLOW_PAUSE_AFTER_ROWS,
                "mysql_before_t_null": m_before_pause,
                "mysql_before_d_t": m_before_pause_d,
                "mysql_before_e_t": m_before_pause_e,
            },
            capability=CAPABILITY,
        )

        h.checkpoint(f"arm_slow_barrier_{label}")
        t_slow = time.perf_counter()
        wire.send_msg(b"Q", b"COPY public.bulk_slow TO STDOUT\x00")
        hdr = wire.read_msg()
        h.check(hdr is not None and hdr[0] == b"H", f"{label}: expected H, got {hdr!r}")
        slow_header = verify_copy_out_header(h, hdr[1], expected_cols=2)

        first_rows: list[tuple[int, str]] = []
        for idx in range(1, SLOW_PAUSE_AFTER_ROWS + 1):
            msg = wire.read_msg()
            h.check(msg is not None and msg[0] == b"d", f"{label}: row #{idx} msg={msg!r}")
            row = parse_copy_text_row(h, msg[1])
            h.check(row == expected_slow_row(idx), f"{label}: row #{idx} mismatch")
            first_rows.append(row)

        pause_window_start_ts = round(time.time(), 6)
        h.checkpoint(f"slow_paused_{label}")
        cp_paused = read_rust_checkpoint(h.evidence_dir, f"slow_paused_{label}")
        h.record_stage(
            pause_case,
            "paused_at_barrier",
            "pg",
            {"protocol": label, "paused_after_rows": len(first_rows), "rust_cp": cp_paused},
            capability=CAPABILITY,
        )

        # While PG is paused inside AfterRowEmitted(20), run 3 normal M reads +
        # 1 prepared M read on D.t_null plus D.t and E.t on the SAME connection M.
        m_during_reads = [
            mysql_read_t_null(h, m_conn, m_conn_id, f"slow_paused_{label}_read_{i}")
            for i in range(1, 4)
        ]
        m_during_prep = mysql_read_t_null_prepared(
            h, m_conn, m_conn_id, f"slow_paused_{label}_prepared"
        )
        m_during_d = mysql_read_t(h, m_conn, m_conn_id, h.db_d, 10, f"slow_paused_d_{label}")
        m_during_e = mysql_read_t(h, m_conn, m_conn_id, h.db_e, 90, f"slow_paused_e_{label}")

        # Prove M finished strictly BEFORE the barrier is released.
        h.checkpoint(f"slow_still_paused_{label}")
        cp_still_paused = read_rust_checkpoint(h.evidence_dir, f"slow_still_paused_{label}")
        pause_window_release_ts = round(time.time(), 6)
        for item in (*m_during_reads, m_during_prep, m_during_d, m_during_e):
            h.check(
                item["start_ts"] >= pause_window_start_ts - 0.05
                and item["end_ts"] <= pause_window_release_ts + 0.05,
                f"{label}: M query {item['phase']} outside pause window",
            )
        h.record_stage(
            pause_case,
            "mysql_during_pause_verified",
            "mysql",
            {
                "protocol": label,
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

        # Release barrier and drain remaining 300 rows.
        h.checkpoint(f"release_slow_barrier_{label}")
        rest_rows: list[tuple[int, str]] = []
        saw_done = False
        cmd_tag = ""
        ready_state = ""
        while True:
            msg = wire.read_msg()
            h.check(msg is not None, f"{label}: unexpected EOF draining slow COPY after release")
            tag, body = msg
            if tag == b"d":
                rest_rows.append(parse_copy_text_row(h, body))
            elif tag == b"c":
                saw_done = True
            elif tag == b"C":
                cmd_tag = body.rstrip(b"\x00").decode("utf-8", errors="replace")
            elif tag == b"Z":
                ready_state = body.decode("ascii", errors="replace")
                break
            elif tag == b"E":
                raise AssertionError(
                    f"{label}: unexpected ErrorResponse after resume: {parse_error_fields(body)}"
                )
            else:
                raise AssertionError(f"{label}: unexpected tag {tag!r} after resume")

        slow_elapsed_ms = round((time.perf_counter() - t_slow) * 1000.0, 3)
        h.check(saw_done, f"{label}: missing CopyDone after slow resume")
        h.check(cmd_tag == f"COPY {SLOW_TOTAL_ROWS}", f"{label}: cmd_tag={cmd_tag!r}")
        h.check(ready_state == "I", f"{label}: ready_state={ready_state!r}")
        h.check(len(first_rows) == SLOW_PAUSE_AFTER_ROWS, f"{label}: first_rows={len(first_rows)}")
        h.check(
            len(rest_rows) == SLOW_TOTAL_ROWS - SLOW_PAUSE_AFTER_ROWS,
            f"{label}: rest_rows={len(rest_rows)}",
        )
        pause_sha = verify_ordered_rows(
            h,
            first_rows + rest_rows,
            SLOW_TOTAL_ROWS,
            expected_slow_row,
            f"slow_paused_resume_{label}",
        )
        h.check(pause_sha == bulk_slow_sha, f"{label}: pause/resume sha mismatch")

        h.checkpoint(f"slow_barrier_drained_{label}")
        cp_drained = read_rust_checkpoint(h.evidence_dir, f"slow_barrier_drained_{label}")

        # Post-resume reads on BOTH same PG wire and persistent MySQL M.
        pg_post_msgs, pg_post_tx = wire_simple_query_ok(
            h, wire, "SELECT v FROM public.t WHERE id = 1"
        )
        h.check(pg_post_tx == "I", f"{label}: pg_post_tx={pg_post_tx!r}")
        pg_post_rows = [parse_data_row(b) for t, b in pg_post_msgs if t == b"D"]
        h.check(pg_post_rows == [[b"10"]], f"{label}: pg_post_rows={pg_post_rows!r}")

        m_after_t_null = mysql_read_t_null(h, m_conn, m_conn_id, f"after_slow_resume_{label}")
        m_after_d = mysql_read_t(h, m_conn, m_conn_id, h.db_d, 10, f"after_slow_resume_d_{label}")
        m_after_e = mysql_read_t(h, m_conn, m_conn_id, h.db_e, 90, f"after_slow_resume_e_{label}")

        h.record_stage(
            pause_case,
            "after_recovery",
            "dual",
            {
                "protocol": label,
                "sha256": pause_sha,
                "pg_post_v": "10",
                "pg_post_tx": pg_post_tx,
                "mysql_after_t_null": m_after_t_null,
                "mysql_after_d_t": m_after_d,
                "mysql_after_e_t": m_after_e,
                "rust_drained_cp": cp_drained,
            },
            capability=CAPABILITY,
        )
        h.record_case(
            pause_case,
            {
                "mechanism": "deterministic_copy_out_barrier",
                "proves_real_os_backpressure": False,
                "protocol": label,
                "max_batch_rows": SLOW_BATCH_ROWS,
                "header": slow_header,
                "paused_after_rows": len(first_rows),
                "resumed_rows": len(rest_rows),
                "total_rows": len(first_rows) + len(rest_rows),
                "sha256": pause_sha,
                "cmd_tag": cmd_tag,
                "ready_state": ready_state,
                "copy_elapsed_ms": slow_elapsed_ms,
                "pause_window_start_ts": pause_window_start_ts,
                "pause_window_release_ts": pause_window_release_ts,
                "mysql_before_t_null": m_before_pause,
                "mysql_during_pause_reads": m_during_reads,
                "mysql_during_pause_prepared": m_during_prep,
                "mysql_during_pause_d_t": m_during_d,
                "mysql_during_pause_e_t": m_during_e,
                "mysql_after_t_null": m_after_t_null,
                "mysql_after_d_t": m_after_d,
                "mysql_after_e_t": m_after_e,
                "rust_checkpoints": {
                    "paused": cp_paused,
                    "still_paused": cp_still_paused,
                    "drained": cp_drained,
                },
            },
            category="business",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=ref_replayed,
            exact_reference_replayed=exact_ref_replayed,
        )
    finally:
        h.close_pg_wire(wire, graceful=True)

    # =========================================================================
    # 3. Real OS kernel TCP send-buffer blocked-send slow-read (`bulk_slow_os`,
    #    96 x 32 KiB ~3 MiB, SO_SNDBUF=16 KiB, SO_RCVBUF=16 KiB, NO synthetic
    #    pause barrier, paced at frozen 512 KiB/s on resume).
    # =========================================================================
    os_case = f"slow_os_backpressure_{label}"
    m_before_os = mysql_read_t_null(h, m_conn, m_conn_id, f"before_os_slow_{label}")
    m_before_os_d = mysql_read_t(h, m_conn, m_conn_id, h.db_d, 10, f"before_os_slow_d_{label}")
    m_before_os_e = mysql_read_t(h, m_conn, m_conn_id, h.db_e, 90, f"before_os_slow_e_{label}")
    h.record_stage(
        os_case,
        "before",
        "dual",
        {
            "protocol": label,
            "policy_version": POLICY_VERSION,
            "target_rate_bps": SLOW_RATE_BPS,
            "pause_hold_ms": PAUSE_HOLD_MS,
            "blocked_threshold_ms": BLOCKED_THRESHOLD_MS,
            "reclaim_deadline_ms": RECLAIM_DEADLINE_MS,
            "tuned_sock_buf": TUNED_SOCK_BUF,
            "mysql_before_t_null": m_before_os,
            "mysql_before_d_t": m_before_os_d,
            "mysql_before_e_t": m_before_os_e,
        },
        capability=CAPABILITY,
    )

    h.checkpoint(f"arm_os_slow_{label}")
    os_wire = open_tuned_pg_wire(h, h.db_d, version, TUNED_SOCK_BUF)
    try:
        wire_configure_rc(h, os_wire)

        t_os_start = time.perf_counter()
        os_wire.send_msg(b"Q", b"COPY public.bulk_slow_os TO STDOUT\x00")
        os_hdr = os_wire.read_msg()
        h.check(os_hdr is not None and os_hdr[0] == b"H", f"{label} os: expected H, got {os_hdr!r}")
        os_header = verify_copy_out_header(h, os_hdr[1], expected_cols=2)

        os_prefix_rows: list[tuple[int, str]] = []
        for idx in range(1, OS_SLOW_PREFIX_ROWS + 1):
            msg = os_wire.read_msg()
            h.check(msg is not None and msg[0] == b"d", f"{label} os: prefix #{idx} msg={msg!r}")
            row = parse_copy_text_row(h, msg[1])
            h.check(row == expected_os_slow_row(idx), f"{label} os: prefix #{idx} mismatch")
            os_prefix_rows.append(row)

        # Stop reading from os_wire so server fills kernel loopback buffers and
        # blocks genuinely in OS socket write() (NO synthetic server barrier).
        os_stall_confirm_start = time.perf_counter()
        h.checkpoint(f"confirm_os_slow_blocked_{label}")
        stall_observed_ts = round(time.time(), 6)
        cp_os_blocked = read_rust_checkpoint(h.evidence_dir, f"confirm_os_slow_blocked_{label}")
        h.check(
            cp_os_blocked.get("copy_out", {}).get("write_backpressure_events", 0) >= 1,
            f"{label} os: missing real OS write_backpressure_events: {cp_os_blocked!r}",
        )
        h.check(
            cp_os_blocked.get("copy_out", {}).get("active_writing_frames", 0) >= 1,
            f"{label} os: missing active_writing_frames: {cp_os_blocked!r}",
        )
        h.record_stage(
            os_case,
            "os_blocked_send_confirmed",
            "pg",
            {
                "protocol": label,
                "prefix_rows": len(os_prefix_rows),
                "stall_observed_ts": stall_observed_ts,
                "rust_cp": cp_os_blocked,
            },
            capability=CAPABILITY,
        )

        # During genuine OS kernel send-buffer stall, execute 3 normal M reads +
        # 1 prepared M read on D.t_null plus D.t and E.t on persistent M, then
        # hold the full frozen PAUSE_HOLD_MS (250 ms) while PG stays blocked.
        m_os_reads = [
            mysql_read_t_null(h, m_conn, m_conn_id, f"os_blocked_{label}_read_{i}")
            for i in range(1, 4)
        ]
        m_os_prep = mysql_read_t_null_prepared(
            h, m_conn, m_conn_id, f"os_blocked_{label}_prepared"
        )
        m_os_d = mysql_read_t(h, m_conn, m_conn_id, h.db_d, 10, f"os_blocked_d_{label}")
        m_os_e = mysql_read_t(h, m_conn, m_conn_id, h.db_e, 90, f"os_blocked_e_{label}")

        time.sleep(PAUSE_HOLD_MS / 1000.0)

        # Confirm on Rust that PG is STILL blocked in OS write() right after M
        # finishes — proving M completed strictly DURING real OS send backpressure.
        h.checkpoint(f"verify_os_slow_still_blocked_{label}")
        stall_resume_ts = round(time.time(), 6)
        cp_os_still_blocked = read_rust_checkpoint(
            h.evidence_dir, f"verify_os_slow_still_blocked_{label}"
        )
        h.check(
            cp_os_still_blocked.get("copy_out", {}).get("active_writing_frames", 0) >= 1,
            f"{label} os: PG was not still blocked when M finished: {cp_os_still_blocked!r}",
        )
        for item in (*m_os_reads, m_os_prep, m_os_d, m_os_e):
            h.check(
                item["start_ts"] >= stall_observed_ts - 0.05
                and item["end_ts"] <= stall_resume_ts + 0.05,
                f"{label} os: M query {item['phase']} outside real OS blocked window",
            )
        h.record_stage(
            os_case,
            "mysql_during_os_blocked_verified",
            "mysql",
            {
                "protocol": label,
                "stall_observed_ts": stall_observed_ts,
                "stall_resume_ts": stall_resume_ts,
                "stall_window_ms": round((time.perf_counter() - os_stall_confirm_start) * 1000.0, 3),
                "mysql_reads": m_os_reads,
                "mysql_prepared": m_os_prep,
                "mysql_d_t": m_os_d,
                "mysql_e_t": m_os_e,
                "rust_still_blocked_cp": cp_os_still_blocked,
            },
            capability=CAPABILITY,
        )

        # Resume draining remaining 93 rows paced at frozen SLOW_RATE_BPS (512 KiB/s).
        os_rest_rows: list[tuple[int, str]] = []
        paced_bytes = 0
        pace_start = time.perf_counter()
        saw_done = False
        cmd_tag = ""
        ready_state = ""
        while True:
            msg = os_wire.read_msg()
            h.check(msg is not None, f"{label} os: unexpected EOF during paced slow-read resume")
            tag, body = msg
            if tag == b"d":
                os_rest_rows.append(parse_copy_text_row(h, body))
                paced_bytes += len(body) + 5
                target_elapsed = paced_bytes / float(SLOW_RATE_BPS)
                actual_elapsed = time.perf_counter() - pace_start
                if target_elapsed > actual_elapsed:
                    time.sleep(target_elapsed - actual_elapsed)
            elif tag == b"c":
                saw_done = True
            elif tag == b"C":
                cmd_tag = body.rstrip(b"\x00").decode("utf-8", errors="replace")
            elif tag == b"Z":
                ready_state = body.decode("ascii", errors="replace")
                break
            elif tag == b"E":
                raise AssertionError(
                    f"{label} os: unexpected ErrorResponse during slow-read resume: {parse_error_fields(body)}"
                )
            else:
                raise AssertionError(f"{label} os: unexpected tag {tag!r} during slow-read resume")

        paced_elapsed_s = max(time.perf_counter() - pace_start, 0.001)
        effective_read_bps = round(paced_bytes / paced_elapsed_s, 1)
        os_total_elapsed_ms = round((time.perf_counter() - t_os_start) * 1000.0, 3)
        h.check(saw_done, f"{label} os: missing CopyDone")
        h.check(cmd_tag == f"COPY {OS_SLOW_TOTAL_ROWS}", f"{label} os: cmd_tag={cmd_tag!r}")
        h.check(ready_state == "I", f"{label} os: ready_state={ready_state!r}")
        h.check(
            effective_read_bps <= SLOW_RATE_BPS * 1.45,
            f"{label} os: effective_read_bps={effective_read_bps} exceeded 1.45x target {SLOW_RATE_BPS}",
        )
        os_sha = verify_ordered_rows(
            h,
            os_prefix_rows + os_rest_rows,
            OS_SLOW_TOTAL_ROWS,
            expected_os_slow_row,
            f"slow_os_backpressure_{label}",
        )
        h.check(os_sha == bulk_slow_os_sha, f"{label} os: SHA-256 mismatch")

        # Post-resume recovery read on the SAME PG wire connection.
        pg_os_post_msgs, pg_os_post_tx = wire_simple_query_ok(
            h, os_wire, "SELECT v FROM public.t WHERE id = 1"
        )
        h.check(pg_os_post_tx == "I", f"{label} os: pg_post_tx={pg_os_post_tx!r}")
        pg_os_post_rows = [parse_data_row(b) for t, b in pg_os_post_msgs if t == b"D"]
        h.check(pg_os_post_rows == [[b"10"]], f"{label} os: pg_post_rows={pg_os_post_rows!r}")
    finally:
        h.close_pg_wire(os_wire, graceful=True)

    # Confirm Rust resources & COPY OUT accounting converged back to baseline
    # within frozen RECLAIM_DEADLINE_MS (5000ms), and collect peak counters.
    h.checkpoint(f"verify_os_slow_reclaimed_{label}")
    cp_os_reclaimed = read_rust_checkpoint(h.evidence_dir, f"verify_os_slow_reclaimed_{label}")
    h.check(
        cp_os_reclaimed.get("copy_out", {}).get("active_sessions") == 0,
        f"{label} os: active_sessions did not converge: {cp_os_reclaimed!r}",
    )
    h.check(
        cp_os_reclaimed.get("copy_out", {}).get("write_backpressure_events", 0) >= 1,
        f"{label} os: missing post-reclaim write_backpressure_events: {cp_os_reclaimed!r}",
    )

    m_after_os = mysql_read_t_null(h, m_conn, m_conn_id, f"after_os_slow_{label}")
    m_after_os_d = mysql_read_t(h, m_conn, m_conn_id, h.db_d, 10, f"after_os_slow_d_{label}")
    m_after_os_e = mysql_read_t(h, m_conn, m_conn_id, h.db_e, 90, f"after_os_slow_e_{label}")

    h.record_stage(
        os_case,
        "after_recovery",
        "dual",
        {
            "protocol": label,
            "sha256": os_sha,
            "paced_bytes": paced_bytes,
            "paced_elapsed_s": round(paced_elapsed_s, 3),
            "effective_read_bps": effective_read_bps,
            "mysql_after_t_null": m_after_os,
            "mysql_after_d_t": m_after_os_d,
            "mysql_after_e_t": m_after_os_e,
            "rust_reclaimed_cp": cp_os_reclaimed,
        },
        capability=CAPABILITY,
    )
    h.record_case(
        os_case,
        {
            "mechanism": "real_os_tcp_send_backpressure",
            "proves_real_os_backpressure": True,
            "policy_version": POLICY_VERSION,
            "protocol": label,
            "header": os_header,
            "tuned_socket_buf_bytes": TUNED_SOCK_BUF,
            "prefix_rows_before_stall": len(os_prefix_rows),
            "resumed_rows": len(os_rest_rows),
            "total_rows": len(os_prefix_rows) + len(os_rest_rows),
            "sha256": os_sha,
            "cmd_tag": cmd_tag,
            "ready_state": ready_state,
            "target_rate_bps": SLOW_RATE_BPS,
            "effective_read_bps": effective_read_bps,
            "paced_bytes": paced_bytes,
            "paced_elapsed_s": round(paced_elapsed_s, 3),
            "copy_elapsed_ms": os_total_elapsed_ms,
            "stall_observed_ts": stall_observed_ts,
            "stall_resume_ts": stall_resume_ts,
            "mysql_before_t_null": m_before_os,
            "mysql_during_os_blocked_reads": m_os_reads,
            "mysql_during_os_blocked_prepared": m_os_prep,
            "mysql_during_os_blocked_d_t": m_os_d,
            "mysql_during_os_blocked_e_t": m_os_e,
            "mysql_after_t_null": m_after_os,
            "mysql_after_d_t": m_after_os_d,
            "mysql_after_e_t": m_after_os_e,
            "rust_checkpoints": {
                "blocked": cp_os_blocked,
                "still_blocked": cp_os_still_blocked,
                "reclaimed": cp_os_reclaimed,
            },
        },
        category="business",
        capability=CAPABILITY,
        dialect="dual",
        local_passed=True,
        reference_replayed=ref_replayed,
        exact_reference_replayed=exact_ref_replayed,
    )


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        "22-slow", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        # Scope boundary: COPY OUT slow-read backpressure cannot be extrapolated
        # to ordinary SELECT queries (tracked separately under upstream Task 18).
        h.unverified.append(
            "ordinary_select_slow_read_backpressure (COPY OUT path verified; ordinary SELECT not extrapolated, tracked by upstream Task 18)"
        )

        pg_ref = h.open_pg_reference()
        my_ref = h.open_mysql_reference()

        # Persistent MySQL connection M held across all slow-read phases.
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

        # Verify PG public.t <-> MySQL D.t mapping across Simple, PQexecParams,
        # and Parse/Describe/Bind/Execute/Sync (`PQprepare`/`PQdescribePrepared`/`PQexecPrepared`).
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

        prep_res = h.pg_prepare(pg_init, "t22_init_stmt", "SELECT v FROM public.t WHERE id = $1", [OID_INT4])
        h.check(prep_res["status"] == PGRES_COMMAND_OK, f"pg_prepare={prep_res!r}")
        desc_res = h.pg_describe_prepared(pg_init, "t22_init_stmt")
        h.check(desc_res["status"] == PGRES_COMMAND_OK, f"pg_describe_prepared={desc_res!r}")
        exec_prep_res = h.pg_exec_prepared(pg_init, "t22_init_stmt", ["1"], [0], 0)
        h.check(exec_prep_res["status"] == PGRES_TUPLES_OK, f"pg_exec_prepared={exec_prep_res!r}")
        h.check(exec_prep_res["rows_text"] == [["10"]], f"exec_prep_res={exec_prep_res!r}")
        h.close_pg(pg_init)

        m_base_null = mysql_read_t_null(h, m_conn, m_conn_id, "baseline")
        m_base_prep = mysql_read_t_null_prepared(h, m_conn, m_conn_id, "baseline_prepared")
        m_base_d = mysql_read_t(h, m_conn, m_conn_id, db_d, 10, "baseline_d")
        m_base_e = mysql_read_t(h, m_conn, m_conn_id, db_e, 90, "baseline_e")

        bulk_slow_sha = expected_bulk_slow_sha256()
        bulk_slow_os_sha = expected_bulk_slow_os_sha256()

        # Run real reference differential calibration (isolated objects, verified cleanup).
        pg_ref_report: dict[str, Any] = {}
        my_ref_report: dict[str, Any] = {}
        pg_replayed = False
        pg_exact = False
        my_replayed = False
        if pg_ref is not None:
            pg_ref_report = run_pg_reference_calibration(
                h, pg_ref, local_simple_t, local_ext_t, bulk_slow_sha, bulk_slow_os_sha
            )
            pg_replayed = True
        if my_ref is not None:
            my_ref_report = run_mysql_reference_calibration(h, my_ref, m_base_null, m_base_prep)
            my_replayed = True

        business_case_ids = [
            "slow_normal_control_3.0",
            "slow_paused_resume_3.0",
            "slow_os_backpressure_3.0",
            "slow_normal_control_3.2",
            "slow_paused_resume_3.2",
            "slow_os_backpressure_3.2",
        ]
        if pg_replayed:
            pg_exact_flags = [h.mark_pg_reference_replayed(cid) for cid in business_case_ids]
            pg_exact = all(pg_exact_flags)
        if my_replayed:
            for cid in business_case_ids:
                h.mark_mysql_reference_replayed(cid)

        h.record_case(
            "slow_baseline_dual_entry",
            {
                "frozen_spec": {
                    "policy_version": POLICY_VERSION,
                    "slow_read_rate_bytes_per_sec": SLOW_RATE_BPS,
                    "pause_resume_hold_ms": PAUSE_HOLD_MS,
                    "blocked_send_observation_threshold_ms": BLOCKED_THRESHOLD_MS,
                    "resource_reclaim_deadline_ms": RECLAIM_DEADLINE_MS,
                    "max_buffered_bytes": MAX_BUFFERED_BYTES,
                    "max_concurrent_copy_out": MAX_CONCURRENT,
                    "max_write_stall_duration_ms": WRITE_STALL_TIMEOUT_MS,
                    "max_total_duration_ms": TOTAL_DURATION_MS,
                    "tuned_socket_buf_bytes": TUNED_SOCK_BUF,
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
            reference_replayed=pg_replayed and my_replayed,
            exact_reference_replayed=pg_exact and my_replayed,
        )

        ref_flags = {
            "pg_replayed": pg_replayed,
            "pg_exact": pg_exact,
            "mysql_replayed": my_replayed,
        }
        for label, version in (("3.0", PROTOCOL_VERSION_30), ("3.2", PROTOCOL_VERSION_32)):
            run_protocol_round(
                h,
                m_conn,
                m_conn_id,
                label,
                version,
                bulk_slow_sha,
                bulk_slow_os_sha,
                ref_flags,
            )

        # Final health verification across libpq modes & persistent MySQL connection M.
        final_modes: list[dict[str, Any]] = []
        for mode_label, extra in h.protocol_modes():
            pg_chk = h.open_pg(db_d, extra_params=extra)
            try:
                h.pg_exec_ok(
                    pg_chk, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"
                )
                r_simple = h.pg_read_ordered_rows(pg_chk, "public.t")
                h.check(r_simple["rows_text"] == [["1", "10"]], f"{mode_label}: simple={r_simple!r}")
                r_ext = h.pg_exec_params(
                    pg_chk,
                    "SELECT v FROM public.t WHERE id = $1",
                    param_types=[OID_INT4],
                    param_values=["1"],
                    param_formats=[0],
                    result_format=0,
                )
                h.check(r_ext["rows_text"] == [["10"]], f"{mode_label}: ext={r_ext!r}")
                stmt_name = f"t22_final_{mode_label.replace('.', '_')}"
                p_res = h.pg_prepare(
                    pg_chk, stmt_name, "SELECT v FROM public.t WHERE id = $1", [OID_INT4]
                )
                h.check(p_res["status"] == PGRES_COMMAND_OK, f"{mode_label}: prepare={p_res!r}")
                d_res = h.pg_describe_prepared(pg_chk, stmt_name)
                h.check(d_res["status"] == PGRES_COMMAND_OK, f"{mode_label}: describe={d_res!r}")
                e_res = h.pg_exec_prepared(pg_chk, stmt_name, ["1"], [0], 0)
                h.check(e_res["rows_text"] == [["10"]], f"{mode_label}: exec_prep={e_res!r}")
                h.check(h.pg_tx_status(pg_chk) == "I", f"{mode_label}: tx!=I")
                final_modes.append(
                    {
                        "mode": mode_label,
                        "protocol_version": h.pq.protocol_version(pg_chk),
                        "simple_rows": r_simple["rows_text"],
                        "simple_fields": r_simple["fields"],
                        "extended_rows": r_ext["rows_text"],
                        "extended_fields": pg_field_meta(r_ext),
                        "prepared_rows": e_res["rows_text"],
                        "prepared_describe_fields": pg_field_meta(d_res),
                    }
                )
            finally:
                h.close_pg(pg_chk)

        m_final_null = mysql_read_t_null(h, m_conn, m_conn_id, "final")
        m_final_prep = mysql_read_t_null_prepared(h, m_conn, m_conn_id, "final_prepared")
        m_final_d = mysql_read_t(h, m_conn, m_conn_id, db_d, 10, "final_d")
        m_final_e = mysql_read_t(h, m_conn, m_conn_id, db_e, 90, "final_e")
        h.check(m_conn.connection_id == m_conn_id, "persistent M connection_id drifted at end")
        h.check(m_conn.ping()["ok"], "persistent MySQL M ping failed")

        # Independent post-run state check before marking cleanup_verified.
        ind_m = h.open_mysql(db_d)
        try:
            ind_d = h.mysql_read_ordered_rows(ind_m, db_d, "t")
            ind_e = h.mysql_read_ordered_rows(ind_m, db_e, "t")
            h.check(ind_d["rows"] == [["1", "10"]], f"independent D.t={ind_d!r}")
            h.check(ind_e["rows"] == [["1", "90"]], f"independent E.t={ind_e!r}")
        finally:
            h.close_mysql(ind_m)

        h.record_case(
            "slow_final_health",
            {
                "pg_modes": final_modes,
                "persistent_mysql_connection_id": m_conn_id,
                "mysql_t_null": m_final_null,
                "mysql_t_null_prepared": m_final_prep,
                "mysql_d_t": m_final_d,
                "mysql_e_t": m_final_e,
                "independent_state_check": {"d_t": [["1", "10"]], "e_t": [["1", "90"]]},
            },
            category="health",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=pg_replayed and my_replayed,
            exact_reference_replayed=pg_exact and my_replayed,
        )
        if not h.cleanup_errors:
            h.mark_cleanup_verified()


if __name__ == "__main__":
    main()
