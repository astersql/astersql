# Copyright 2026 AsterSQL.
"""Task 25: Dual-entry coexistence acceptance during PG connection close / disconnect.

Covers 5 PG-only disconnect scenarios (never closing the server):
  1. `disconnect_normal_terminate`: uncommitted UPDATE v=15 + graceful libpq PQfinish (`X`)
  2. `disconnect_abnormal_eof`: uncommitted UPDATE v=16 + abrupt raw TCP EOF without `X`
  3. `disconnect_active_materialize`: uncommitted UPDATE v=17 + abrupt disconnect while paused
     at `CopyOutBarrierPoint::ActiveReadBeforeFirstBatch`
  4. `disconnect_active_after_row`: uncommitted UPDATE v=18 + abrupt disconnect while paused
     at `CopyOutBarrierPoint::AfterRowEmitted { after_rows: 5 }`
  5. `disconnect_active_blocked_send`: uncommitted UPDATE v=19 + abrupt disconnect while paused
     at `CopyOutWriteBlockGuard(CleanBoundary)`

In every round:
  - Preserves a before-disconnect baseline read on persistent MySQL `M` (and for active COPY
    OUT rounds, proves the before-disconnect read completed strictly while PG was paused at the
    18号 COPY OUT barrier);
  - Consumes 18号's worker-reap pause hook (`PgPauseWorkerReapGuard`) so Rust deterministically
    observes that disconnect has taken effect (`active=0`, `sockets=0`, `running_workers=0`,
    `open_contexts=0`, `copy_out.active_sessions=0`, uncommitted write rolled back) WHILE
    worker-handle reclaim/join has NOT yet completed (`workers>=1`, `finished_worker_handles>=1`,
    `pending_join_workers>=1`), interleaves `M` reads (`D.t_null` COM_QUERY + COM_STMT, `D.t=10`,
    `E.t=90`) strictly inside that cleanup window, and proves temporal containment against
    `rust_checkpoints.jsonl`;
  - Releases the reap pause and verifies full resource/guard/worker reclaim to exact zero
    baseline within the frozen reclaim deadline (`5000 ms`) WITHOUT closing the server;
  - Opens a fresh PG `A2` (`3.0`/`3.2`) confirming initial `I` state and Simple/Extended/Prepared
    reads of `public.t` == `[["1", "10"]]`.

COPY OUT disconnect observations are NOT extrapolated to ordinary SELECT barriers.
"""
from __future__ import annotations

import ctypes as c
import json
import os
import socket
import struct
import sys
import threading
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
    LibpqClient,
    MysqlWireClient,
    RawPgWire,
    mysql_col_meta,
    parse_coexist_args,
    parse_data_row,
    parse_error_fields,
    pg_field_meta,
    redact_text,
)

PGRES_COPY_OUT = 3
_MYSQL_STR_TYPES = {MYSQL_TYPE_VARCHAR, MYSQL_TYPE_VAR_STRING, MYSQL_TYPE_STRING}
_CAPABILITY = "WIRE-LIFECYCLE+DIALECT-IDENTITY-COEXIST"
_MYSQL_COL_KEYS = (
    "catalog",
    "schema",
    "table",
    "org_table",
    "name",
    "org_name",
    "type_code",
    "flags",
    "charset",
    "length",
    "decimals",
)


def now_ms() -> int:
    return int(time.time() * 1000)


def bind_extra_libpq(pq: LibpqClient) -> tuple[Any, Any, Any]:
    lib = pq._lib
    pq_socket = getattr(lib, "PQsocket")
    pq_socket.restype = c.c_int
    pq_socket.argtypes = [c.c_void_p]

    pq_get_copy_data = getattr(lib, "PQgetCopyData")
    pq_get_copy_data.restype = c.c_int
    pq_get_copy_data.argtypes = [c.c_void_p, c.POINTER(c.c_void_p), c.c_int]

    pq_freemem = getattr(lib, "PQfreemem")
    pq_freemem.restype = None
    pq_freemem.argtypes = [c.c_void_p]
    return pq_socket, pq_get_copy_data, pq_freemem


def read_last_rust_checkpoint(evidence_dir: Path, cp_name: str) -> dict[str, Any]:
    cp_path = evidence_dir / "rust_checkpoints.jsonl"
    assert cp_path.is_file(), f"missing rust_checkpoints.jsonl after checkpoint {cp_name}"
    last: dict[str, Any] | None = None
    for line in cp_path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        rec = json.loads(line)
        if rec.get("checkpoint") == cp_name:
            last = rec
    assert last is not None, f"checkpoint {cp_name!r} not found in {cp_path}"
    return last


def verify_copy_out_header(
    h: CoexistHarness, body: bytes, expected_cols: int = 2, context: str = ""
) -> dict[str, Any]:
    h.check(len(body) >= 3, f"[{context}] CopyOutResponse too short: {body!r}")
    overall_fmt = body[0]
    (ncols,) = struct.unpack_from("!H", body, 1)
    h.check(overall_fmt == 0, f"[{context}] expected text COPY OUT format 0, got {overall_fmt}")
    h.check(ncols == expected_cols, f"[{context}] expected {expected_cols} columns, got {ncols}")
    col_fmts = list(struct.unpack_from(f"!{ncols}H", body, 3))
    h.check(col_fmts == [0] * expected_cols, f"[{context}] unexpected col_fmts: {col_fmts!r}")
    return {"overall_format": overall_fmt, "num_columns": ncols, "column_formats": col_fmts}


def verify_mysql_t_null_columns(
    h: CoexistHarness, columns: list[dict[str, Any]], context: str
) -> list[dict[str, Any]]:
    h.check(len(columns) == 3, f"[{context}] expected 3 columns for D.t_null, got {columns!r}")
    h.check(
        [col["name"] for col in columns] == ["id", "v", "note"],
        f"[{context}] unexpected D.t_null column names: {columns!r}",
    )
    h.check(
        columns[0]["type_code"] == MYSQL_TYPE_LONG,
        f"[{context}] D.t_null.id type_code mismatch: {columns[0]!r}",
    )
    h.check(
        columns[1]["type_code"] == MYSQL_TYPE_LONG,
        f"[{context}] D.t_null.v type_code mismatch: {columns[1]!r}",
    )
    h.check(
        columns[2]["type_code"] in _MYSQL_STR_TYPES,
        f"[{context}] D.t_null.note type_code mismatch: {columns[2]!r}",
    )
    for col in columns:
        for key in _MYSQL_COL_KEYS:
            h.check(
                key in col,
                f"[{context}] missing ColumnDefinition41 field {key} in {col!r}",
            )
    return columns


class PersistentMysqlProbe:
    """Tracks ONE persistent MySQL connection M across all disconnect scenarios."""

    def __init__(
        self,
        h: CoexistHarness,
        m_conn: MysqlWireClient,
        deadline_ms: int,
    ) -> None:
        self.h = h
        self.conn = m_conn
        self.initial_connection_id = int(m_conn.connection_id)
        self.deadline_ms = int(deadline_ms)
        self.query_count = 0
        self.error_count = 0

    def _assert_same_conn(self, phase: str) -> None:
        self.h.check(
            int(self.conn.connection_id) == self.initial_connection_id,
            f"[{phase}] MySQL M connection_id drifted: initial={self.initial_connection_id}, "
            f"current={self.conn.connection_id}",
        )
        self.h.check(
            self.error_count == 0,
            f"[{phase}] persistent MySQL M error_count must be 0, got {self.error_count}",
        )

    def read_t_null(self, phase: str) -> dict[str, Any]:
        self._assert_same_conn(phase)
        sql = f"SELECT id, v, note FROM `{self.h.db_d}`.`t_null` ORDER BY id"
        start_ts = now_ms()
        t0 = time.perf_counter()
        res = self.conn.query(sql)
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 3)
        end_ts = now_ms()
        self.query_count += 1
        if not res["ok"]:
            self.error_count += 1
        self.h.check(res["ok"], f"[{phase}] MySQL COM_QUERY D.t_null failed: {res!r}")
        self.h.check(
            res["rows"] == [["1", "10", None]],
            f"[{phase}] D.t_null rows mismatch: {res!r}",
        )
        cols = verify_mysql_t_null_columns(self.h, mysql_col_meta(res), phase)
        within_deadline = elapsed_ms <= self.deadline_ms
        self.h.check(
            within_deadline,
            f"[{phase}] MySQL D.t_null exceeded deadline {self.deadline_ms}ms: {elapsed_ms}ms",
        )
        return {
            "phase": phase,
            "path": "COM_QUERY",
            "sql": sql,
            "connection_id": self.conn.connection_id,
            "error_count": self.error_count,
            "start_ts_ms": start_ts,
            "end_ts_ms": end_ts,
            "elapsed_ms": elapsed_ms,
            "deadline_ms": self.deadline_ms,
            "within_deadline": within_deadline,
            "rows": res["rows"],
            "row_count": len(res["rows"]),
            "col_count": len(cols),
            "columns": cols,
            "warnings": res["warnings"],
            "status_flags": res["status_flags"],
        }

    def read_t_null_prepared(self, phase: str) -> dict[str, Any]:
        self._assert_same_conn(phase)
        sql = f"SELECT id, v, note FROM `{self.h.db_d}`.`t_null` WHERE id = ?"
        start_ts = now_ms()
        t0 = time.perf_counter()
        prep = self.conn.stmt_prepare(sql)
        if not prep["ok"]:
            self.error_count += 1
        self.h.check(prep["ok"], f"[{phase}] COM_STMT_PREPARE D.t_null failed: {prep!r}")
        stmt_id = prep["stmt_id"]
        try:
            exec_res = self.conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
            elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 3)
            end_ts = now_ms()
            self.query_count += 1
            if not exec_res["ok"]:
                self.error_count += 1
            self.h.check(
                exec_res["ok"], f"[{phase}] COM_STMT_EXECUTE D.t_null failed: {exec_res!r}"
            )
            self.h.check(
                exec_res["rows"] == [["1", "10", None]],
                f"[{phase}] COM_STMT_EXECUTE D.t_null rows mismatch: {exec_res!r}",
            )
            cols = verify_mysql_t_null_columns(self.h, mysql_col_meta(exec_res), phase)
        finally:
            self.conn.stmt_close(stmt_id)
        within_deadline = elapsed_ms <= self.deadline_ms
        self.h.check(
            within_deadline,
            f"[{phase}] MySQL prepared D.t_null exceeded deadline {self.deadline_ms}ms: {elapsed_ms}ms",
        )
        return {
            "phase": phase,
            "path": "COM_STMT",
            "sql": sql,
            "param_values": [1],
            "connection_id": self.conn.connection_id,
            "error_count": self.error_count,
            "start_ts_ms": start_ts,
            "end_ts_ms": end_ts,
            "elapsed_ms": elapsed_ms,
            "deadline_ms": self.deadline_ms,
            "within_deadline": within_deadline,
            "rows": exec_res["rows"],
            "row_count": len(exec_res["rows"]),
            "col_count": len(cols),
            "columns": cols,
            "warnings": exec_res["warnings"],
            "status_flags": exec_res["status_flags"],
        }

    def read_t_ordered(
        self, db_name: str, expected_v: int, phase: str
    ) -> dict[str, Any]:
        self._assert_same_conn(phase)
        sql = f"SELECT id, v FROM `{db_name}`.`t` ORDER BY id"
        start_ts = now_ms()
        t0 = time.perf_counter()
        res = self.conn.query(sql)
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 3)
        end_ts = now_ms()
        self.query_count += 1
        if not res["ok"]:
            self.error_count += 1
        self.h.check(res["ok"], f"[{phase}] MySQL read {db_name}.t failed: {res!r}")
        self.h.check(
            res["rows"] == [["1", str(expected_v)]],
            f"[{phase}] MySQL {db_name}.t expected [['1', '{expected_v}']], got {res['rows']!r}",
        )
        cols = mysql_col_meta(res)
        self.h.check(
            [c["name"] for c in cols] == ["id", "v"],
            f"[{phase}] unexpected {db_name}.t columns: {cols!r}",
        )
        within_deadline = elapsed_ms <= self.deadline_ms
        self.h.check(
            within_deadline,
            f"[{phase}] MySQL {db_name}.t read exceeded deadline {self.deadline_ms}ms: {elapsed_ms}ms",
        )
        return {
            "phase": phase,
            "path": "COM_QUERY",
            "sql": sql,
            "connection_id": self.conn.connection_id,
            "error_count": self.error_count,
            "start_ts_ms": start_ts,
            "end_ts_ms": end_ts,
            "elapsed_ms": elapsed_ms,
            "deadline_ms": self.deadline_ms,
            "within_deadline": within_deadline,
            "rows": res["rows"],
            "row_count": len(res["rows"]),
            "col_count": len(cols),
            "columns": cols,
            "warnings": res["warnings"],
            "status_flags": res["status_flags"],
        }

    def read_window_bundle(self, label: str) -> dict[str, Any]:
        t_null = self.read_t_null(f"{label}_t_null")
        t_null_prep = self.read_t_null_prepared(f"{label}_t_null_prepared")
        d_t = self.read_t_ordered(self.h.db_d, 10, f"{label}_d_t")
        e_t = self.read_t_ordered(self.h.db_e, 90, f"{label}_e_t")
        return {
            "connection_id": self.conn.connection_id,
            "error_count": self.error_count,
            "window_start_ts_ms": t_null["start_ts_ms"],
            "window_end_ts_ms": e_t["end_ts_ms"],
            "d_t_null": t_null,
            "d_t_null_prepared": t_null_prep,
            "d_t": d_t,
            "e_t": e_t,
        }


def wire_simple_query_ok(
    h: CoexistHarness, wire: RawPgWire, sql: str, context: str
) -> tuple[list[tuple[bytes, bytes]], str]:
    wire.send_msg(b"Q", sql.encode("utf-8") + b"\x00")
    msgs = wire.read_until_ready()
    h.check(
        bool(msgs) and msgs[-1][0] == b"Z",
        f"[{context}] missing ReadyForQuery for {sql!r}: {msgs!r}",
    )
    for tag, body in msgs:
        if tag == b"E":
            raise AssertionError(
                f"[{context}] unexpected PG wire error for {sql!r}: {parse_error_fields(body)}"
            )
    return msgs, msgs[-1][1].decode("ascii", errors="replace")


def wire_begin_and_update(
    h: CoexistHarness, wire: RawPgWire, new_v: int, context: str
) -> dict[str, Any]:
    _, tx = wire_simple_query_ok(
        h, wire, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED", context
    )
    h.check(tx == "I", f"[{context}] expected I after SET ISOLATION, got {tx!r}")
    ctx_msgs, tx = wire_simple_query_ok(
        h, wire, "SELECT current_database(), current_schema()", context
    )
    ctx_rows = [
        [cell.decode("utf-8") if cell is not None else None for cell in parse_data_row(body)]
        for tag, body in ctx_msgs
        if tag == b"D"
    ]
    h.check(
        ctx_rows == [[h.db_d, "public"]] and tx == "I",
        f"[{context}] raw wire identity mismatch: rows={ctx_rows!r} tx={tx!r}",
    )
    _, tx = wire_simple_query_ok(h, wire, "BEGIN", context)
    h.check(tx == "T", f"[{context}] expected T after BEGIN, got {tx!r}")
    upd_msgs, tx = wire_simple_query_ok(
        h, wire, f"UPDATE public.t SET v = {new_v} WHERE id = 1", context
    )
    cmd_tags = [
        body.rstrip(b"\x00").decode("ascii", errors="replace")
        for tag, body in upd_msgs
        if tag == b"C"
    ]
    h.check(
        cmd_tags == ["UPDATE 1"] and tx == "T",
        f"[{context}] UPDATE {new_v} mismatch: tags={cmd_tags!r} tx={tx!r}",
    )
    msgs, tx = wire_simple_query_ok(
        h, wire, "SELECT id, v FROM public.t ORDER BY id", context
    )
    h.check(tx == "T", f"[{context}] expected T after own SELECT, got {tx!r}")
    rows = [
        [cell.decode("utf-8") if cell is not None else None for cell in parse_data_row(body)]
        for tag, body in msgs
        if tag == b"D"
    ]
    h.check(
        rows == [["1", str(new_v)]],
        f"[{context}] PG own read expected [['1', '{new_v}']], got {rows!r}",
    )
    return {
        "current_database": ctx_rows[0][0],
        "current_schema": ctx_rows[0][1],
        "update_command_tag": cmd_tags[0],
        "own_rows": rows,
        "tx_status": tx,
    }


def select_protocol_params(
    h: CoexistHarness, want_version: str
) -> tuple[str, dict[str, str]]:
    if want_version in ("3.0", "3.2") and h.pq.lib_version() >= 180000:
        return (
            want_version,
            {
                "min_protocol_version": want_version,
                "max_protocol_version": want_version,
            },
        )
    return ("default", {})


def verify_fresh_pg_a2(
    h: CoexistHarness,
    want_proto: str,
    stmt_prefix: str,
    phase: str,
) -> dict[str, Any]:
    proto_label, extra = select_protocol_params(h, want_proto)
    conn_a2 = h.open_pg(h.db_d, extra_params=extra)
    try:
        init_tx = h.pg_tx_status(conn_a2)
        h.check(init_tx == "I", f"[{phase}] fresh PG A2 initial tx_status != I: {init_tx!r}")
        h.pg_exec_ok(conn_a2, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        ctx = h.capture_pg_session_context(conn_a2)
        h.check(
            ctx["current_database"] == h.db_d and ctx["current_schema"] == "public",
            f"[{phase}] A2 db/schema mismatch: {ctx}",
        )
        h.check(
            ctx["transaction_isolation"] == "read committed",
            f"[{phase}] A2 isolation mismatch: {ctx}",
        )
        r_simple = h.pg_read_ordered_rows(conn_a2, "public.t")
        h.check(
            r_simple["rows_text"] == [["1", "10"]],
            f"[{phase}] A2 Simple SELECT public.t mismatch: {r_simple!r}",
        )
        h.check(r_simple["tx_status"] == "I", f"[{phase}] A2 Simple tx_status != I")

        r_ext = h.pg_exec_params(
            conn_a2,
            "SELECT id, v FROM public.t WHERE id = $1 ORDER BY id",
            param_types=[OID_INT4],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        h.check(
            r_ext["status"] == PGRES_TUPLES_OK and r_ext["rows_text"] == [["1", "10"]],
            f"[{phase}] A2 Extended PQexecParams mismatch: {r_ext!r}",
        )
        h.check(h.pg_tx_status(conn_a2) == "I", f"[{phase}] A2 Extended tx_status != I")

        prep_name = f"st_disc_{stmt_prefix}"
        prep_obs = h.pg_prepare(
            conn_a2,
            prep_name,
            "SELECT id, v FROM public.t WHERE id = $1 ORDER BY id",
            param_types=[OID_INT4],
        )
        h.check(
            prep_obs["status"] == PGRES_COMMAND_OK,
            f"[{phase}] A2 PQprepare failed: {prep_obs!r}",
        )
        desc_obs = h.pg_describe_prepared(conn_a2, prep_name)
        h.check(
            desc_obs["status"] == PGRES_COMMAND_OK,
            f"[{phase}] A2 PQdescribePrepared failed: {desc_obs!r}",
        )
        exec_prep = h.pg_exec_prepared(
            conn_a2,
            prep_name,
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        h.check(
            exec_prep["status"] == PGRES_TUPLES_OK and exec_prep["rows_text"] == [["1", "10"]],
            f"[{phase}] A2 PQexecPrepared mismatch: {exec_prep!r}",
        )
        h.pg_exec_ok(conn_a2, f"DEALLOCATE {prep_name}")
        h.check(h.pg_tx_status(conn_a2) == "I", f"[{phase}] A2 final tx_status != I")

        return {
            "phase": phase,
            "protocol": proto_label,
            "negotiated_protocol": h.pq.protocol_version(conn_a2),
            "initial_tx_status": init_tx,
            "final_tx_status": h.pg_tx_status(conn_a2),
            "session_context": ctx,
            "simple": r_simple,
            "extended": {
                "rows_text": r_ext["rows_text"],
                "command": r_ext["command"],
                "fields": pg_field_meta(r_ext),
                "tx_status": h.pg_tx_status(conn_a2),
            },
            "prepared": {
                "describe_fields": pg_field_meta(desc_obs),
                "rows_text": exec_prep["rows_text"],
                "command": exec_prep["command"],
                "fields": pg_field_meta(exec_prep),
                "tx_status": h.pg_tx_status(conn_a2),
            },
        }
    finally:
        h.close_pg(conn_a2)


def verify_bidirectional_identity(
    h: CoexistHarness,
    m_probe: PersistentMysqlProbe,
    m_conn: MysqlWireClient,
) -> dict[str, Any]:
    """Verify public.t <-> D.t bidirectional mapping, catalog metadata, and E.t sentinel."""
    pg_ctx_by_proto: dict[str, dict[str, Any]] = {}
    for proto_label, extra_params in h.protocol_modes():
        conn = h.open_pg(h.db_d, extra_params=extra_params)
        try:
            h.pg_exec_ok(conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            ctx = h.capture_pg_session_context(conn)
            h.check(
                ctx["current_database"] == h.db_d and ctx["current_schema"] == "public",
                f"[setup:{proto_label}] db/schema mismatch: {ctx}",
            )
            h.check(
                ctx["transaction_isolation"] == "read committed",
                f"[setup:{proto_label}] isolation mismatch: {ctx}",
            )
            h.check(ctx["tx_status"] == "I", f"[setup:{proto_label}] initial tx_status != I")
            pg_ctx_by_proto[proto_label] = ctx
        finally:
            h.close_pg(conn)

    pg_conn = h.open_pg(h.db_d)
    try:
        h.pg_exec_ok(pg_conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        cat_obs = h.pg_exec_ok(
            pg_conn,
            "SELECT table_schema, table_name FROM information_schema.tables "
            "WHERE table_name IN ('t', 't_null', 'bulk_cancel') ORDER BY table_name",
        )
        cat_names = [row[1] for row in cat_obs["rows_text"]]
        h.check(
            "t" in cat_names and "t_null" in cat_names and "bulk_cancel" in cat_names,
            f"[setup] catalog missing expected tables: {cat_obs!r}",
        )
        bulk_cnt = h.pg_exec_ok(pg_conn, "SELECT COUNT(*) FROM public.bulk_cancel")
        h.check(
            bulk_cnt["rows_text"] == [["60"]],
            f"[setup] expected 60 rows in public.bulk_cancel, got {bulk_cnt!r}",
        )

        pg_init_rows = h.pg_read_ordered_rows(pg_conn, "public.t")
        h.check(pg_init_rows["rows_text"] == [["1", "10"]], f"[setup] PG init t: {pg_init_rows}")
        m_init_d = m_probe.read_t_ordered(h.db_d, 10, "setup_init_d")
        m_init_e = m_probe.read_t_ordered(h.db_e, 90, "setup_init_e")

        # Bidirectional write check PG -> MySQL -> PG.
        upd_pg = h.pg_exec_ok(pg_conn, "UPDATE public.t SET v = 12 WHERE id = 1")
        h.check(upd_pg["command"] == "UPDATE 1", f"[setup] PG bidir UPDATE failed: {upd_pg}")
        m_after_pg = m_probe.read_t_ordered(h.db_d, 12, "setup_bidir_pg_to_mysql")
        m_sentinel_1 = m_probe.read_t_ordered(h.db_e, 90, "setup_bidir_sentinel_1")

        upd_my = h.mysql_ok(m_conn, f"UPDATE `{h.db_d}`.`t` SET v = 10 WHERE id = 1")
        h.check(upd_my["affected_rows"] == 1, f"[setup] MySQL restore UPDATE failed: {upd_my}")
        pg_after_my = h.pg_read_ordered_rows(pg_conn, "public.t")
        h.check(
            pg_after_my["rows_text"] == [["1", "10"]],
            f"[setup] PG read after MySQL restore mismatch: {pg_after_my}",
        )
        m_sentinel_2 = m_probe.read_t_ordered(h.db_e, 90, "setup_bidir_sentinel_2")

        return {
            "pg_session_contexts": pg_ctx_by_proto,
            "catalog_tables": cat_obs["rows_text"],
            "bulk_cancel_row_count": int(bulk_cnt["rows_text"][0][0]),
            "pg_initial_t": pg_init_rows,
            "mysql_initial_d_t": m_init_d,
            "mysql_initial_e_t": m_init_e,
            "bidir_mysql_saw_pg_12": m_after_pg["rows"],
            "bidir_pg_saw_mysql_10": pg_after_my["rows_text"],
            "sentinel_e_checks": [m_sentinel_1["rows"], m_sentinel_2["rows"]],
        }
    finally:
        h.close_pg(pg_conn)


def _abrupt_shutdown_libpq_socket(pq_socket: Any, conn: Any) -> bool:
    """Force TCP EOF without sending PG Terminate ('X') by shutting down the dup'd fd."""
    fd = int(pq_socket(conn))
    if fd < 0:
        return False
    dup_sock = socket.fromfd(fd, socket.AF_INET, socket.SOCK_STREAM)
    try:
        try:
            dup_sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
    finally:
        dup_sock.close()
    return True


def run_pg_reference_disconnect_calibration(
    h: CoexistHarness,
    pg_ref: Any,
    pq_socket: Any,
    pq_get_copy_data: Any,
    pq_freemem: Any,
) -> dict[str, Any]:
    """Replay normal terminate, abnormal EOF, and active COPY OUT disconnect on PG reference."""
    ref_schema = f"pg20_ref25_{os.getpid()}_{int(time.time() * 1000) % 1000000}"
    ref_obs = h.open_pg_reference_extra()
    h.check(ref_obs is not None, "PG reference observer connection could not be opened")
    h.pg_exec_ok(
        pg_ref, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED"
    )
    h.pg_exec_ok(
        ref_obs, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED"
    )

    ref_results: dict[str, Any] = {
        "schema": ref_schema,
        "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
        "modes": {},
        "cleanup_verified": False,
    }

    def wait_ref_backend_gone(pid: int, label: str) -> None:
        deadline = time.perf_counter() + 10.0
        while time.perf_counter() < deadline:
            res = h.pg_exec_ok(
                ref_obs, f"SELECT pid FROM pg_stat_activity WHERE pid = {pid}"
            )
            if not res["rows_text"]:
                return
            time.sleep(0.02)
        h.check(False, f"[pg_ref:{label}] backend pid {pid} still in pg_stat_activity after 10s")

    def verify_ref_a2(label: str) -> dict[str, Any]:
        conn2 = h.open_pg_reference_extra()
        h.check(conn2 is not None, f"[pg_ref:{label}] failed to open fresh A2")
        try:
            h.check(h.pg_tx_status(conn2) == "I", f"[pg_ref:{label}] A2 initial tx != I")
            h.pg_exec_ok(
                conn2,
                "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
            )
            s_rows = h.pg_read_ordered_rows(conn2, f"{ref_schema}.t")
            h.check(
                s_rows["rows_text"] == [["1", "10"]],
                f"[pg_ref:{label}] A2 Simple SELECT mismatch: {s_rows}",
            )
            e_obs = h.pg_exec_params(
                conn2,
                f"SELECT id, v FROM {ref_schema}.t WHERE id = $1 ORDER BY id",
                param_types=[OID_INT4],
                param_values=["1"],
                param_formats=[0],
                result_format=0,
            )
            h.check(
                e_obs["status"] == PGRES_TUPLES_OK and e_obs["rows_text"] == [["1", "10"]],
                f"[pg_ref:{label}] A2 Extended SELECT mismatch: {e_obs}",
            )
            h.check(h.pg_tx_status(conn2) == "I", f"[pg_ref:{label}] A2 final tx != I")
            return {
                "tx_status": h.pg_tx_status(conn2),
                "simple_rows": s_rows["rows_text"],
                "simple_fields": s_rows["fields"],
                "extended_rows": e_obs["rows_text"],
                "extended_fields": pg_field_meta(e_obs),
            }
        finally:
            h.close_pg(conn2)

    try:
        h.pg_exec_ok(pg_ref, f"CREATE SCHEMA {ref_schema}")
        h.pg_exec_ok(pg_ref, f"CREATE TABLE {ref_schema}.t (id INT PRIMARY KEY, v INT)")
        h.pg_exec_ok(pg_ref, f"INSERT INTO {ref_schema}.t VALUES (1, 10)")
        h.pg_exec_ok(
            pg_ref,
            f"CREATE TABLE {ref_schema}.bulk_cancel (id INT PRIMARY KEY, payload VARCHAR(128))",
        )
        h.pg_exec_ok(
            pg_ref,
            f"INSERT INTO {ref_schema}.bulk_cancel "
            f"SELECT g, 'cancel_' || lpad(g::text, 4, '0') || '_' || repeat('c', 64) "
            f"FROM generate_series(1, 60) g",
        )

        # 1. normal_terminate (graceful PQfinish / `X`)
        c1 = h.open_pg_reference_extra()
        h.check(c1 is not None, "[pg_ref:normal_terminate] open failed")
        pid1 = h.pq.backend_pid(c1)
        h.pg_exec_ok(
            c1, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED"
        )
        h.pg_exec_ok(c1, "BEGIN")
        h.pg_exec_ok(c1, f"UPDATE {ref_schema}.t SET v = 15 WHERE id = 1")
        h.check(
            h.pg_read_ordered_rows(ref_obs, f"{ref_schema}.t")["rows_text"] == [["1", "10"]],
            "[pg_ref:normal_terminate] observer saw uncommitted 15",
        )
        h.close_pg(c1)
        wait_ref_backend_gone(pid1, "normal_terminate")
        h.check(
            h.pg_read_ordered_rows(ref_obs, f"{ref_schema}.t")["rows_text"] == [["1", "10"]],
            "[pg_ref:normal_terminate] post-close observer did not see rollback to 10",
        )
        ref_results["modes"]["normal_terminate"] = verify_ref_a2("normal_terminate")

        # 2. abnormal_eof (abrupt TCP FIN without Terminate `X`)
        c2 = h.open_pg_reference_extra()
        h.check(c2 is not None, "[pg_ref:abnormal_eof] open failed")
        pid2 = h.pq.backend_pid(c2)
        h.pg_exec_ok(
            c2, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED"
        )
        h.pg_exec_ok(c2, "BEGIN")
        h.pg_exec_ok(c2, f"UPDATE {ref_schema}.t SET v = 16 WHERE id = 1")
        h.check(
            h.pg_read_ordered_rows(ref_obs, f"{ref_schema}.t")["rows_text"] == [["1", "10"]],
            "[pg_ref:abnormal_eof] observer saw uncommitted 16",
        )
        h.check(
            _abrupt_shutdown_libpq_socket(pq_socket, c2),
            "[pg_ref:abnormal_eof] failed to shutdown underlying TCP socket",
        )
        h.close_pg(c2)
        wait_ref_backend_gone(pid2, "abnormal_eof")
        h.check(
            h.pg_read_ordered_rows(ref_obs, f"{ref_schema}.t")["rows_text"] == [["1", "10"]],
            "[pg_ref:abnormal_eof] post-EOF observer did not see rollback to 10",
        )
        ref_results["modes"]["abnormal_eof"] = verify_ref_a2("abnormal_eof")

        # 3. active COPY OUT disconnect (abrupt TCP EOF during active COPY TO STDOUT)
        c3 = h.open_pg_reference_extra()
        h.check(c3 is not None, "[pg_ref:active_copy] open failed")
        pid3 = h.pq.backend_pid(c3)
        h.pg_exec_ok(
            c3, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED"
        )
        h.pg_exec_ok(c3, "BEGIN")
        h.pg_exec_ok(c3, f"UPDATE {ref_schema}.t SET v = 17 WHERE id = 1")
        wstate: dict[str, Any] = {"rows_received": 0, "done": False}
        # Emit >4 KiB per row so PG18 flushes its 8 KiB output buffer every ~2 rows (~100ms)
        # and promptly detects abrupt client TCP EOF without waiting for all 60 rows.
        copy_sql = (
            f"COPY (SELECT b.id, b.payload || repeat('x', 4096) FROM {ref_schema}.bulk_cancel b "
            f"CROSS JOIN LATERAL (SELECT pg_sleep(0.05), b.id AS _keep) s) TO STDOUT"
        )

        def ref_copy_worker() -> None:
            try:
                res = h.pq.exec_simple(c3, copy_sql)
                if res:
                    st = int(h.pq.PQresultStatus(res))
                    h.pq.PQclear(res)
                    if st == PGRES_COPY_OUT:
                        while True:
                            buf_ptr = c.c_void_p()
                            rc = int(pq_get_copy_data(c3, c.byref(buf_ptr), 0))
                            try:
                                if rc > 0:
                                    wstate["rows_received"] += 1
                                else:
                                    break
                            finally:
                                if buf_ptr.value:
                                    pq_freemem(buf_ptr.value)
                        while True:
                            r = h.pq.PQgetResult(c3)
                            if not r:
                                break
                            h.pq.PQclear(r)
            finally:
                wstate["done"] = True

        worker = threading.Thread(target=ref_copy_worker, daemon=True)
        worker.start()
        try:
            active_seen = False
            deadline = time.perf_counter() + 10.0
            while time.perf_counter() < deadline:
                act = h.pg_exec_ok(
                    ref_obs,
                    f"SELECT state FROM pg_stat_activity "
                    f"WHERE pid = {pid3} AND state = 'active' AND query LIKE 'COPY %'",
                )
                if act["rows_text"]:
                    active_seen = True
                    break
                time.sleep(0.02)
            h.check(active_seen, "[pg_ref:active_copy] timed out waiting for active COPY")
            h.check(
                h.pg_read_ordered_rows(ref_obs, f"{ref_schema}.t")["rows_text"] == [["1", "10"]],
                "[pg_ref:active_copy] observer saw uncommitted 17 during active COPY",
            )
            h.check(
                _abrupt_shutdown_libpq_socket(pq_socket, c3),
                "[pg_ref:active_copy] failed to shutdown active COPY TCP socket",
            )
            worker.join(timeout=10.0)
            h.check(not worker.is_alive(), "[pg_ref:active_copy] worker hung after TCP shutdown")
        finally:
            if not worker.is_alive():
                h.close_pg(c3)
        wait_ref_backend_gone(pid3, "active_copy")
        h.check(
            h.pg_read_ordered_rows(ref_obs, f"{ref_schema}.t")["rows_text"] == [["1", "10"]],
            "[pg_ref:active_copy] post-disconnect observer did not see rollback to 10",
        )
        active_a2 = verify_ref_a2("active_copy")
        active_a2["rows_received_before_disconnect"] = wstate["rows_received"]
        ref_results["modes"]["active_copy"] = active_a2
    finally:
        try:
            h.pg_exec_ok(pg_ref, f"DROP SCHEMA IF EXISTS {ref_schema} CASCADE")
            chk = h.pg_exec_ok(
                pg_ref,
                f"SELECT schema_name FROM information_schema.schemata "
                f"WHERE schema_name = '{ref_schema}'",
            )
            h.check(
                chk["rows_text"] == [],
                f"[pg_ref] schema {ref_schema} still present after DROP: {chk}",
            )
            ref_results["cleanup_verified"] = True
        except Exception as exc:
            h.cleanup_errors.append(f"pg_ref_cleanup: {redact_text(str(exc))}")
        if ref_obs is not None:
            h.close_pg(ref_obs)

    return ref_results


def run_mysql_reference_calibration(
    h: CoexistHarness,
    my_ref: MysqlWireClient,
    local_t_null_cols: list[dict[str, Any]],
) -> dict[str, Any]:
    """Replay COM_QUERY & COM_STMT reads of D.t_null, D.t, E.t on MySQL 8 reference."""
    suffix = f"{os.getpid()}_{int(time.time() * 1000) % 1000000}"
    ref_d = f"pg20_ref25_d_{suffix}"
    ref_e = f"pg20_ref25_e_{suffix}"
    res_info: dict[str, Any] = {
        "ref_d": ref_d,
        "ref_e": ref_e,
        "version": h.reference_info.get("mysql", {}).get("version", ""),
        "metadata_deltas": [],
        "cleanup_verified": False,
    }
    try:
        h.mysql_ok(my_ref, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.mysql_ok(my_ref, "SET autocommit = 1")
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

        q_null = h.mysql_ok(
            my_ref, f"SELECT id, v, note FROM `{ref_d}`.`t_null` ORDER BY id"
        )
        h.check(
            q_null["rows"] == [["1", "10", None]],
            f"[mysql_ref] COM_QUERY t_null mismatch: {q_null}",
        )
        ref_cols = verify_mysql_t_null_columns(
            h, mysql_col_meta(q_null), "mysql_ref_t_null"
        )

        prep = my_ref.stmt_prepare(
            f"SELECT id, v, note FROM `{ref_d}`.`t_null` WHERE id = ?"
        )
        h.check(prep["ok"], f"[mysql_ref] COM_STMT_PREPARE failed: {prep}")
        stmt_id = prep["stmt_id"]
        try:
            exec_res = my_ref.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
            h.check(
                exec_res["ok"] and exec_res["rows"] == [["1", "10", None]],
                f"[mysql_ref] COM_STMT_EXECUTE mismatch: {exec_res}",
            )
            verify_mysql_t_null_columns(
                h, mysql_col_meta(exec_res), "mysql_ref_t_null_prepared"
            )
        finally:
            my_ref.stmt_close(stmt_id)

        q_d = h.mysql_ok(my_ref, f"SELECT id, v FROM `{ref_d}`.`t` ORDER BY id")
        q_e = h.mysql_ok(my_ref, f"SELECT id, v FROM `{ref_e}`.`t` ORDER BY id")
        h.check(q_d["rows"] == [["1", "10"]], f"[mysql_ref] D.t mismatch: {q_d}")
        h.check(q_e["rows"] == [["1", "90"]], f"[mysql_ref] E.t mismatch: {q_e}")

        deltas: list[dict[str, Any]] = []
        for lc, rc in zip(local_t_null_cols, ref_cols):
            h.check(
                lc["name"] == rc["name"]
                and lc["type_code"] == rc["type_code"]
                and lc["decimals"] == rc["decimals"],
                f"[mysql_ref] core ColumnDefinition41 mismatch: local={lc}, ref={rc}",
            )
            for k in ("flags", "charset", "length"):
                if lc[k] != rc[k]:
                    deltas.append(
                        {"column": lc["name"], "field": k, "local": lc[k], "ref": rc[k]}
                    )
        res_info["t_null_columns_ref"] = ref_cols
        res_info["metadata_deltas"] = deltas
        res_info["d_t_rows"] = q_d["rows"]
        res_info["e_t_rows"] = q_e["rows"]
    finally:
        try:
            h.mysql_ok(my_ref, f"DROP DATABASE IF EXISTS `{ref_d}`")
            h.mysql_ok(my_ref, f"DROP DATABASE IF EXISTS `{ref_e}`")
            chk = h.mysql_ok(
                my_ref,
                f"SELECT SCHEMA_NAME FROM information_schema.schemata "
                f"WHERE SCHEMA_NAME IN ('{ref_d}', '{ref_e}')",
            )
            h.check(
                chk["rows"] == [],
                f"[mysql_ref] ref databases remained after DROP: {chk}",
            )
            res_info["cleanup_verified"] = True
        except Exception as exc:
            h.cleanup_errors.append(f"mysql_ref_cleanup: {redact_text(str(exc))}")

    return res_info


def compare_pg_fields_with_ref(
    h: CoexistHarness,
    local_fields: list[dict[str, Any]],
    ref_fields: list[dict[str, Any]],
    context: str,
) -> dict[str, Any]:
    h.check(
        len(local_fields) == len(ref_fields),
        f"[{context}] PG field count mismatch: local={local_fields}, ref={ref_fields}",
    )
    deltas: list[dict[str, Any]] = []
    for lf, rf in zip(local_fields, ref_fields):
        for k in ("name", "oid", "size", "mod", "format"):
            h.check(
                lf[k] == rf[k],
                f"[{context}] PG field {k} mismatch: local={lf}, ref={rf}",
            )
        for k in ("table", "attribute"):
            if lf[k] != rf[k]:
                deltas.append({"field": lf["name"], "key": k, "local": lf[k], "ref": rf[k]})
    return {
        "matched_core_fields": ["name", "oid", "size", "mod", "format"],
        "origin_deltas": deltas,
    }


def assert_cleanup_window_containment(
    h: CoexistHarness,
    case_id: str,
    disconnect_ts_ms: int,
    cp_entered: dict[str, Any],
    m_during: dict[str, Any],
    cp_still_pending: dict[str, Any],
    cp_reclaimed: dict[str, Any],
) -> dict[str, Any]:
    entered_ts = int(cp_entered["ts_ms"])
    still_pending_ts = int(cp_still_pending["ts_ms"])
    reclaimed_ts = int(cp_reclaimed["ts_ms"])
    m_start = int(m_during["window_start_ts_ms"])
    m_end = int(m_during["window_end_ts_ms"])

    h.check(
        cp_entered["extra"].get("disconnect_effective") is True
        and cp_entered["extra"].get("cleanup_incomplete") is True,
        f"[{case_id}] cleanup window checkpoint missing effective/incomplete flags: {cp_entered}",
    )
    h.check(
        cp_still_pending["extra"].get("cleanup_still_pending") is True,
        f"[{case_id}] cleanup still-pending checkpoint missing flag: {cp_still_pending}",
    )
    h.check(
        disconnect_ts_ms <= entered_ts,
        f"[{case_id}] cleanup window entered ({entered_ts}) before disconnect ({disconnect_ts_ms})",
    )
    h.check(
        entered_ts <= m_start and m_end <= still_pending_ts,
        f"[{case_id}] M during-cleanup reads [{m_start}, {m_end}] fell outside "
        f"cleanup window [{entered_ts}, {still_pending_ts}]",
    )
    h.check(
        still_pending_ts <= reclaimed_ts,
        f"[{case_id}] reclaim ({reclaimed_ts}) preceded still-pending ({still_pending_ts})",
    )
    h.check(
        int(cp_reclaimed["extra"].get("reaped_delta", 0)) >= 1,
        f"[{case_id}] expected autonomous worker reap_delta >= 1 without server.close(): {cp_reclaimed}",
    )
    h.check(
        cp_reclaimed["lifecycle"]["workers"] == 0
        and cp_reclaimed["lifecycle"]["pending_join_workers"] == 0
        and cp_reclaimed["lifecycle"]["running_workers"] == 0
        and cp_reclaimed["lifecycle"]["open_contexts"] == 0
        and cp_reclaimed["copy_out"]["active_sessions"] == 0
        and cp_reclaimed["copy_out"]["active_buffered_bytes"] == 0
        and cp_reclaimed["copy_out"]["active_in_flight_bytes"] == 0
        and cp_reclaimed["copy_out"]["active_output_bytes"] == 0
        and cp_reclaimed["copy_out"]["open_table_guards"] == 0
        and cp_reclaimed["copy_out"]["open_query_guards"] == 0,
        f"[{case_id}] post-reclaim resources not back to exact zero baseline: {cp_reclaimed}",
    )
    return {
        "disconnect_ts_ms": disconnect_ts_ms,
        "cleanup_window_entered_ts_ms": entered_ts,
        "mysql_during_start_ts_ms": m_start,
        "mysql_during_end_ts_ms": m_end,
        "cleanup_window_still_pending_ts_ms": still_pending_ts,
        "reclaimed_ts_ms": reclaimed_ts,
        "inside_cleanup_window": True,
        "detect_elapsed_ms": cp_entered["extra"].get("detect_elapsed_ms"),
        "reclaim_elapsed_ms": cp_reclaimed["extra"].get("reclaim_elapsed_ms"),
        "reclaim_deadline_ms": cp_reclaimed["extra"].get("reclaim_deadline_ms"),
        "reaped_delta": cp_reclaimed["extra"].get("reaped_delta"),
        "cleanup_window_lifecycle": cp_entered["lifecycle"],
        "reclaimed_lifecycle": cp_reclaimed["lifecycle"],
        "reclaimed_copy_out": cp_reclaimed["copy_out"],
    }


def record_ref_alignment(
    h: CoexistHarness,
    case_id: str,
    local_a2: dict[str, Any],
    pg_ref_mode: dict[str, Any] | None,
    my_ref_cal: dict[str, Any] | None,
) -> tuple[bool, bool, dict[str, Any]]:
    diff_info: dict[str, Any] = {}
    pg_replayed = False
    pg_exact = False
    my_replayed = False
    if pg_ref_mode is not None:
        h.check(
            local_a2["initial_tx_status"] == pg_ref_mode["tx_status"]
            and local_a2["simple"]["rows_text"] == pg_ref_mode["simple_rows"]
            and local_a2["extended"]["rows_text"] == pg_ref_mode["extended_rows"],
            f"[{case_id}] PG ref A2 mismatch: local={local_a2}, ref={pg_ref_mode}",
        )
        diff_info["pg_simple_fields"] = compare_pg_fields_with_ref(
            h, local_a2["simple"]["fields"], pg_ref_mode["simple_fields"], f"{case_id}:pg_simple"
        )
        diff_info["pg_extended_fields"] = compare_pg_fields_with_ref(
            h,
            local_a2["extended"]["fields"],
            pg_ref_mode["extended_fields"],
            f"{case_id}:pg_extended",
        )
        pg_replayed = True
        pg_exact = h.mark_pg_reference_replayed(case_id)
    if my_ref_cal is not None:
        my_replayed = h.mark_mysql_reference_replayed(case_id)
        diff_info["mysql_ref_version"] = my_ref_cal["version"]
        diff_info["mysql_metadata_deltas"] = my_ref_cal["metadata_deltas"]
    ref_replayed = pg_replayed and my_replayed
    exact_ref_replayed = pg_exact and my_replayed
    return ref_replayed, exact_ref_replayed, diff_info


def run_idle_disconnect_scenario(
    h: CoexistHarness,
    m_probe: PersistentMysqlProbe,
    *,
    scenario_key: str,
    case_id: str,
    uncommitted_v: int,
    use_libpq_graceful: bool,
    a2_proto: str,
    pg_ref_mode: dict[str, Any] | None,
    my_ref_cal: dict[str, Any] | None,
) -> None:
    guards_active = False
    conn_a: Any | None = None
    wire_a: RawPgWire | None = None
    try:
        if use_libpq_graceful:
            proto_label, proto_extra = select_protocol_params(h, "3.0")
            conn_a = h.open_pg(h.db_d, extra_params=proto_extra)
            h.pg_exec_ok(conn_a, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            a_ctx = h.capture_pg_session_context(conn_a)
            h.check(a_ctx["tx_status"] == "I", f"[{case_id}] initial tx != I")
            h.pg_exec_ok(conn_a, "BEGIN")
            h.check(h.pg_tx_status(conn_a) == "T", f"[{case_id}] expected T after BEGIN")
            upd = h.pg_exec_ok(
                conn_a, f"UPDATE public.t SET v = {uncommitted_v} WHERE id = 1"
            )
            h.check(upd["command"] == "UPDATE 1", f"[{case_id}] UPDATE failed: {upd}")
            a_own = h.pg_read_ordered_rows(conn_a, "public.t")
            h.check(
                a_own["rows_text"] == [["1", str(uncommitted_v)]],
                f"[{case_id}] own read mismatch: {a_own}",
            )
            pg_before_info: dict[str, Any] = {
                "transport": "libpq_graceful_terminate_X",
                "protocol": proto_label,
                "session_context": a_ctx,
                "own_rows": a_own["rows_text"],
            }
        else:
            proto_label = "3.0"
            wire_a = h.open_pg_wire(dbname=h.db_d, version=PROTOCOL_VERSION_30)
            wire_info = wire_begin_and_update(h, wire_a, uncommitted_v, case_id)
            pg_before_info = {
                "transport": "raw_tcp_eof_without_X",
                "protocol": proto_label,
                "wire_state": wire_info,
            }

        # Before-disconnect baseline read on persistent MySQL M.
        m_before = m_probe.read_window_bundle(f"before_{scenario_key}")
        h.record_stage(
            case_id,
            "before_disconnect",
            "dual",
            {
                "uncommitted_v": uncommitted_v,
                "pg_before": pg_before_info,
                "mysql_before": m_before,
            },
            capability=_CAPABILITY,
        )

        # Arm 18号 worker-reap pause while PG connection is active.
        h.checkpoint(f"arm_disc_{scenario_key}")
        guards_active = True
        cp_armed = read_last_rust_checkpoint(h.evidence_dir, f"arm_disc_{scenario_key}")

        # Trigger PG-only disconnect (NEVER close server).
        disconnect_ts = now_ms()
        if use_libpq_graceful:
            assert conn_a is not None
            h.close_pg(conn_a)
            conn_a = None
        else:
            assert wire_a is not None
            h.close_pg_wire(wire_a, graceful=False)
            wire_a = None

        # Wait until disconnect has taken effect AND worker reap is still pending.
        cp_enter_name = f"wait_disc_cleanup_window_{scenario_key}"
        h.checkpoint(cp_enter_name)
        cp_entered = read_last_rust_checkpoint(h.evidence_dir, cp_enter_name)

        # Interleaved DURING-CLEANUP reads on persistent MySQL M.
        m_during = m_probe.read_window_bundle(f"during_{scenario_key}")

        # Prove worker reap is STILL pending after M's during-cleanup reads completed.
        cp_still_name = f"confirm_disc_cleanup_still_pending_{scenario_key}"
        h.checkpoint(cp_still_name)
        cp_still = read_last_rust_checkpoint(h.evidence_dir, cp_still_name)

        h.record_stage(
            case_id,
            "during_cleanup",
            "dual",
            {
                "disconnect_ts_ms": disconnect_ts,
                "cleanup_window_entered": cp_entered,
                "mysql_during": m_during,
                "cleanup_still_pending": cp_still,
            },
            capability=_CAPABILITY,
        )

        # Release reap pause and verify full resource reclaim without server.close().
        cp_rel_name = f"release_disc_{scenario_key}"
        h.checkpoint(cp_rel_name)
        guards_active = False
        cp_reclaimed = read_last_rust_checkpoint(h.evidence_dir, cp_rel_name)

        window_proof = assert_cleanup_window_containment(
            h, case_id, disconnect_ts, cp_entered, m_during, cp_still, cp_reclaimed
        )

        # After-reclaim reads on persistent M and fresh PG A2.
        m_after = m_probe.read_window_bundle(f"after_{scenario_key}")
        a2_res = verify_fresh_pg_a2(h, a2_proto, scenario_key, f"after_{scenario_key}")

        cp_a2_closed_name = f"verify_disc_a2_closed_{scenario_key}"
        h.checkpoint(cp_a2_closed_name)
        cp_a2_closed = read_last_rust_checkpoint(h.evidence_dir, cp_a2_closed_name)

        h.record_stage(
            case_id,
            "after_reclaim",
            "dual",
            {
                "mysql_after": m_after,
                "a2": a2_res,
                "a2_closed_lifecycle": cp_a2_closed["lifecycle"],
            },
            capability=_CAPABILITY,
        )

        ref_replayed, exact_ref_replayed, ref_diff = record_ref_alignment(
            h, case_id, a2_res, pg_ref_mode, my_ref_cal
        )
        h.record_case(
            case_id,
            {
                "scenario": scenario_key,
                "protocol": proto_label,
                "uncommitted_v": uncommitted_v,
                "relative_order": [
                    "before_disconnect",
                    "arm_reap_pause",
                    "disconnect_triggered",
                    "cleanup_window_entered",
                    "mysql_during_cleanup",
                    "cleanup_still_pending",
                    "reap_released_and_reclaimed",
                    "mysql_after_reclaim",
                    "pg_a2_verified",
                    "a2_closed_idle",
                ],
                "armed_lifecycle": cp_armed["lifecycle"],
                "window_proof": window_proof,
                "mysql_before": m_before,
                "mysql_during": m_during,
                "mysql_after": m_after,
                "a2": a2_res,
                "reference_diff": ref_diff,
            },
            category="business",
            capability=_CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=ref_replayed,
            exact_reference_replayed=exact_ref_replayed,
        )
    finally:
        if conn_a is not None:
            h.close_pg(conn_a)
        if wire_a is not None:
            h.close_pg_wire(wire_a, graceful=False)
        if guards_active:
            h.checkpoint("cleanup_disc_guards")


def run_active_copy_disconnect_scenario(
    h: CoexistHarness,
    m_probe: PersistentMysqlProbe,
    *,
    stage: str,
    case_id: str,
    uncommitted_v: int,
    wire_version: int,
    wire_proto_label: str,
    a2_protos: list[str],
    pg_ref_mode: dict[str, Any] | None,
    my_ref_cal: dict[str, Any] | None,
) -> None:
    guards_active = False
    wire: RawPgWire | None = None
    try:
        h.checkpoint(f"arm_disc_{stage}")
        guards_active = True
        cp_armed = read_last_rust_checkpoint(h.evidence_dir, f"arm_disc_{stage}")

        wire = h.open_pg_wire(dbname=h.db_d, version=wire_version)
        wire_info = wire_begin_and_update(h, wire, uncommitted_v, case_id)
        wire.send_msg(b"Q", b"COPY public.bulk_cancel TO STDOUT\x00")

        rows_seen = 0
        hdr_info: dict[str, Any] | None = None
        if stage == "materialize":
            hdr = wire.read_msg()
            h.check(hdr is not None and hdr[0] == b"H", f"[{case_id}] expected H, got {hdr!r}")
            hdr_info = verify_copy_out_header(h, hdr[1], expected_cols=2, context=case_id)
            h.checkpoint("wait_disc_materialize")
        elif stage == "after_row":
            hdr = wire.read_msg()
            h.check(hdr is not None and hdr[0] == b"H", f"[{case_id}] expected H, got {hdr!r}")
            hdr_info = verify_copy_out_header(h, hdr[1], expected_cols=2, context=case_id)
            for idx in range(1, 6):
                d_msg = wire.read_msg()
                h.check(
                    d_msg is not None and d_msg[0] == b"d",
                    f"[{case_id}] expected d frame #{idx}, got {d_msg!r}",
                )
                rows_seen += 1
            h.checkpoint("wait_disc_after_row")
        elif stage == "blocked_send":
            # Wait until CopyOutWriteBlockGuard(CleanBoundary) blocks first `d` frame
            # (which flushes `H` to the socket before notifying Rust).
            h.checkpoint("wait_disc_blocked_send")
            hdr = wire.read_msg()
            h.check(hdr is not None and hdr[0] == b"H", f"[{case_id}] expected H, got {hdr!r}")
            hdr_info = verify_copy_out_header(h, hdr[1], expected_cols=2, context=case_id)
        else:
            raise ValueError(f"unknown active disconnect stage: {stage!r}")

        cp_wait = read_last_rust_checkpoint(h.evidence_dir, f"wait_disc_{stage}")
        expected_client_rows = 5 if stage == "after_row" else 0
        h.check(
            rows_seen == expected_client_rows,
            f"[{case_id}] expected {expected_client_rows} client COPY rows, got {rows_seen}",
        )

        # Before-disconnect baseline read on persistent M WHILE PG is paused at the active barrier.
        m_before = m_probe.read_window_bundle(f"before_active_{stage}")

        # Confirm PG is STILL paused at the barrier AND arm 18号 worker-reap pause before disconnect.
        cp_confirm_active_name = f"confirm_disc_active_and_arm_reap_pause_{stage}"
        h.checkpoint(cp_confirm_active_name)
        cp_confirm_active = read_last_rust_checkpoint(h.evidence_dir, cp_confirm_active_name)

        h.check(
            int(cp_wait["ts_ms"]) <= int(m_before["window_start_ts_ms"])
            and int(m_before["window_end_ts_ms"]) <= int(cp_confirm_active["ts_ms"]),
            f"[{case_id}] M before-disconnect read [{m_before['window_start_ts_ms']}, "
            f"{m_before['window_end_ts_ms']}] fell outside active barrier window "
            f"[{cp_wait['ts_ms']}, {cp_confirm_active['ts_ms']}]",
        )
        h.record_stage(
            case_id,
            "before_disconnect_active_barrier",
            "dual",
            {
                "stage": stage,
                "protocol": wire_proto_label,
                "uncommitted_v": uncommitted_v,
                "wire_state": wire_info,
                "copy_out_header": hdr_info,
                "client_rows_received": rows_seen,
                "barrier_wait": cp_wait,
                "mysql_before": m_before,
                "barrier_still_active": cp_confirm_active,
            },
            capability=_CAPABILITY,
        )

        # Abrupt TCP close WITHOUT `X` and WITHOUT manually releasing the COPY OUT barrier:
        # real peer EOF (`!socket.is_peer_alive()`) must wake the paused server worker!
        disconnect_ts = now_ms()
        h.close_pg_wire(wire, graceful=False)
        wire = None

        # Wait until disconnect took effect (COPY OUT aborted, guards/bytes/tx cleaned up)
        # WHILE worker handle reap is still held pending by PgPauseWorkerReapGuard.
        cp_enter_name = f"wait_disc_cleanup_window_{stage}"
        h.checkpoint(cp_enter_name)
        cp_entered = read_last_rust_checkpoint(h.evidence_dir, cp_enter_name)

        # Interleaved DURING-CLEANUP reads on persistent MySQL M.
        m_during = m_probe.read_window_bundle(f"during_active_{stage}")

        # Prove cleanup/reap is STILL pending after M completed its during-cleanup reads.
        cp_still_name = f"confirm_disc_cleanup_still_pending_{stage}"
        h.checkpoint(cp_still_name)
        cp_still = read_last_rust_checkpoint(h.evidence_dir, cp_still_name)

        h.record_stage(
            case_id,
            "during_cleanup",
            "dual",
            {
                "disconnect_ts_ms": disconnect_ts,
                "cleanup_window_entered": cp_entered,
                "mysql_during": m_during,
                "cleanup_still_pending": cp_still,
            },
            capability=_CAPABILITY,
        )

        # Release reap pause & barrier guard; verify full resource/worker reclaim without server.close().
        cp_rel_name = f"release_disc_{stage}"
        h.checkpoint(cp_rel_name)
        guards_active = False
        cp_reclaimed = read_last_rust_checkpoint(h.evidence_dir, cp_rel_name)

        window_proof = assert_cleanup_window_containment(
            h, case_id, disconnect_ts, cp_entered, m_during, cp_still, cp_reclaimed
        )
        if stage in ("after_row", "blocked_send"):
            h.check(
                int(cp_reclaimed["extra"].get("peak_output_bytes", 0)) > 0,
                f"[{case_id}] expected positive peak_output_bytes in {stage}: {cp_reclaimed}",
            )

        # After-reclaim reads on persistent M and fresh PG A2(s).
        m_after = m_probe.read_window_bundle(f"after_active_{stage}")
        a2_results: dict[str, dict[str, Any]] = {}
        for proto in a2_protos:
            key = f"a2_{proto}" if len(a2_protos) > 1 else "a2"
            a2_results[key] = verify_fresh_pg_a2(
                h,
                proto,
                f"{stage}_{proto.replace('.', '_')}",
                f"after_active_{stage}_{proto}",
            )

        cp_a2_closed_name = f"verify_disc_a2_closed_{stage}"
        h.checkpoint(cp_a2_closed_name)
        cp_a2_closed = read_last_rust_checkpoint(h.evidence_dir, cp_a2_closed_name)

        h.record_stage(
            case_id,
            "after_reclaim",
            "dual",
            {
                "mysql_after": m_after,
                "a2": a2_results,
                "a2_closed_lifecycle": cp_a2_closed["lifecycle"],
            },
            capability=_CAPABILITY,
        )

        first_a2 = next(iter(a2_results.values()))
        ref_replayed, exact_ref_replayed, ref_diff = record_ref_alignment(
            h, case_id, first_a2, pg_ref_mode, my_ref_cal
        )
        h.record_case(
            case_id,
            {
                "scenario": f"active_{stage}",
                "protocol": wire_proto_label,
                "uncommitted_v": uncommitted_v,
                "header": hdr_info,
                "client_rows_received_before_disconnect": rows_seen,
                "relative_order": [
                    "arm_copy_out_barrier",
                    "barrier_entered",
                    "mysql_before_disconnect_inside_barrier",
                    "barrier_still_active_and_reap_paused",
                    "abrupt_tcp_eof_without_X",
                    "cleanup_window_entered",
                    "mysql_during_cleanup",
                    "cleanup_still_pending",
                    "reap_released_and_reclaimed",
                    "mysql_after_reclaim",
                    "pg_a2_verified",
                    "a2_closed_idle",
                ],
                "armed_extra": cp_armed["extra"],
                "active_barrier_copy_out": cp_wait["copy_out"],
                "window_proof": window_proof,
                "mysql_before": m_before,
                "mysql_during": m_during,
                "mysql_after": m_after,
                **a2_results,
                "reference_diff": ref_diff,
            },
            category="business",
            capability=_CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=ref_replayed,
            exact_reference_replayed=exact_ref_replayed,
        )
    finally:
        if wire is not None:
            h.close_pg_wire(wire, graceful=False)
        if guards_active:
            h.checkpoint("cleanup_disc_guards")


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    policy_version = os.environ.get("PG20_DISCONNECT_POLICY_VERSION", "pg18-lifecycle-task36-v1")
    reclaim_deadline_ms = int(os.environ.get("PG20_DISCONNECT_RECLAIM_DEADLINE_MS", "5000"))

    with CoexistHarness(
        "25-disconnect", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        pq_socket, pq_get_copy_data, pq_freemem = bind_extra_libpq(h.pq)

        # Record honest scope boundary: COPY OUT disconnect barriers do NOT cover ordinary SELECT.
        h.unverified.append(
            "ordinary_select_active_disconnect_barrier "
            "(COPY OUT disconnect barriers only; ordinary SELECT active disconnect tracked by task 18)"
        )

        pg_ref = h.open_pg_reference()
        my_ref = h.open_mysql_reference()

        # Persistent MySQL connection M kept open across all 5 disconnect scenarios.
        m_conn = h.open_mysql(db_d)
        pg_init = h.open_pg(db_d)
        try:
            h.configure_rc_isolation(pg_init, m_conn)
        finally:
            h.close_pg(pg_init)

        m_ctx = h.capture_mysql_session_context(m_conn)
        h.check(
            m_ctx["transaction_isolation"] == "READ-COMMITTED" and m_ctx["autocommit"] == "1",
            f"[setup] MySQL M RC/autocommit mismatch: {m_ctx}",
        )
        m_probe = PersistentMysqlProbe(h, m_conn, deadline_ms=reclaim_deadline_ms)

        identity_info = verify_bidirectional_identity(h, m_probe, m_conn)
        m_base = m_probe.read_window_bundle("baseline")

        # Ensure zero PG workers remain from setup before arming Scenario 1's reap pause.
        h.checkpoint("verify_disc_baseline_idle")
        cp_base_idle = read_last_rust_checkpoint(h.evidence_dir, "verify_disc_baseline_idle")

        # Run independent reference calibrations (dedicated temp objects, verified cleanup).
        pg_ref_cal: dict[str, Any] | None = None
        if pg_ref is not None:
            pg_ref_cal = run_pg_reference_disconnect_calibration(
                h, pg_ref, pq_socket, pq_get_copy_data, pq_freemem
            )
        my_ref_cal: dict[str, Any] | None = None
        if my_ref is not None:
            my_ref_cal = run_mysql_reference_calibration(
                h, my_ref, m_base["d_t_null"]["columns"]
            )

        h.record_case(
            "disconnect_baseline",
            {
                "policy_version": policy_version,
                "reclaim_deadline_ms": reclaim_deadline_ms,
                "mysql_session_context": m_ctx,
                "identity_verification": identity_info,
                "mysql_baseline": m_base,
                "baseline_idle_lifecycle": cp_base_idle["lifecycle"],
                "pg_reference_calibration": pg_ref_cal,
                "mysql_reference_calibration": my_ref_cal,
            },
            category="setup",
            capability=_CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=pg_ref_cal is not None and my_ref_cal is not None,
            exact_reference_replayed=(
                pg_ref_cal is not None
                and pg_ref_cal.get("server_version_num") == "180006"
                and my_ref_cal is not None
            ),
        )

        pg_modes = pg_ref_cal["modes"] if pg_ref_cal is not None else {}

        # --- Round 1: normal_terminate (v=15, libpq PQfinish / Terminate `X`) ---
        run_idle_disconnect_scenario(
            h,
            m_probe,
            scenario_key="normal_terminate",
            case_id="disconnect_normal_terminate",
            uncommitted_v=15,
            use_libpq_graceful=True,
            a2_proto="3.2",
            pg_ref_mode=pg_modes.get("normal_terminate"),
            my_ref_cal=my_ref_cal,
        )

        # --- Round 2: abnormal_eof (v=16, raw wire TCP EOF without `X`) ---
        run_idle_disconnect_scenario(
            h,
            m_probe,
            scenario_key="abnormal_eof",
            case_id="disconnect_abnormal_eof",
            uncommitted_v=16,
            use_libpq_graceful=False,
            a2_proto="3.0",
            pg_ref_mode=pg_modes.get("abnormal_eof"),
            my_ref_cal=my_ref_cal,
        )

        # --- Round 3: active_materialize (v=17, ActiveReadBeforeFirstBatch) ---
        run_active_copy_disconnect_scenario(
            h,
            m_probe,
            stage="materialize",
            case_id="disconnect_active_materialize",
            uncommitted_v=17,
            wire_version=PROTOCOL_VERSION_32,
            wire_proto_label="3.2",
            a2_protos=["3.2"],
            pg_ref_mode=pg_modes.get("active_copy"),
            my_ref_cal=my_ref_cal,
        )

        # --- Round 4: active_after_row (v=18, AfterRowEmitted { after_rows: 5 }) ---
        run_active_copy_disconnect_scenario(
            h,
            m_probe,
            stage="after_row",
            case_id="disconnect_active_after_row",
            uncommitted_v=18,
            wire_version=PROTOCOL_VERSION_30,
            wire_proto_label="3.0",
            a2_protos=["3.0"],
            pg_ref_mode=pg_modes.get("active_copy"),
            my_ref_cal=my_ref_cal,
        )

        # --- Round 5: active_blocked_send (v=19, CopyOutWriteBlockGuard CleanBoundary) ---
        run_active_copy_disconnect_scenario(
            h,
            m_probe,
            stage="blocked_send",
            case_id="disconnect_active_blocked_send",
            uncommitted_v=19,
            wire_version=PROTOCOL_VERSION_32,
            wire_proto_label="3.2",
            a2_protos=["3.0", "3.2"],
            pg_ref_mode=pg_modes.get("active_copy"),
            my_ref_cal=my_ref_cal,
        )

        # --- Final persistent M health & independent PG verification across all protocol modes ---
        m_final = m_probe.read_window_bundle("final")
        ping_res = m_conn.ping()
        h.check(ping_res["ok"], f"[final] persistent MySQL M COM_PING failed: {ping_res!r}")
        h.check(
            int(m_conn.connection_id) == m_probe.initial_connection_id
            and m_probe.error_count == 0,
            f"[final] persistent MySQL M drifted: conn_id={m_conn.connection_id} "
            f"initial={m_probe.initial_connection_id} errors={m_probe.error_count}",
        )

        final_pg_modes: dict[str, Any] = {}
        for proto_label, _ in h.protocol_modes():
            final_pg_modes[proto_label] = verify_fresh_pg_a2(
                h,
                proto_label,
                f"final_{proto_label.replace('.', '_')}",
                f"final_pg_{proto_label}",
            )

        h.record_case(
            "disconnect_final_health",
            {
                "mysql_connection_id": m_conn.connection_id,
                "mysql_total_queries": m_probe.query_count,
                "mysql_error_count": m_probe.error_count,
                "mysql_ping_ok": ping_res["ok"],
                "mysql_final": m_final,
                "pg_final_modes": final_pg_modes,
            },
            category="health",
            capability=_CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=pg_ref_cal is not None and my_ref_cal is not None,
            exact_reference_replayed=(
                pg_ref_cal is not None
                and pg_ref_cal.get("server_version_num") == "180006"
                and my_ref_cal is not None
            ),
        )

        # Mark all recorded cases cleanup-verified after final independent state verification.
        if (pg_ref_cal is None or pg_ref_cal.get("cleanup_verified")) and (
            my_ref_cal is None or my_ref_cal.get("cleanup_verified")
        ):
            h.mark_cleanup_verified()


if __name__ == "__main__":
    main()
