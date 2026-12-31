# Copyright 2026 AsterSQL.
"""Task 5 (pg_lifecycle_05): Extended query active execution cancel & Sync recovery.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections (using Parse/Bind/Execute
with opened integer parameters OID 23/20, plus libpq pipeline mode) and raw wire
3.0/3.2 exact-frame checks against AsterSQL's canonical shared execution barrier:
  1. Real libpq 18 rounds (protocols 3.0 and 3.2), both without BEGIN and inside
     an explicit transaction (BEGIN):
       - Normal control: prepared SELECT with integer parameter paused at the
         real ActiveInExecution barrier and released without cancel; verifies
         real rows, NULL cell, column OIDs/sizes/typmods, binary int4, NULL int4,
         and int8 parameter execution.
       - Active cancel in pipeline mode: queues prepared SELECT (active barrier
         target) + prepared INSERT (write side effect) + Sync, cancels via real
         PQgetCancel/PQcancel on an independent TCP socket:
           * Cancelled Execute returns 57014 (ERROR), zero CommandComplete/rows
           * Queued INSERT before Sync is discarded (PGRES_PIPELINE_ABORTED)
           * Sync yields Z('I') without BEGIN or Z('E') in explicit transaction
           * In explicit transaction, Sync does NOT clear 'E'; follow-up
             PQexecPrepared fails with 25P02 and remains 'E'; ROLLBACK returns
             to 'I' and rolls back prior uncommitted UPDATE
           * Observer B never sees queued writes or uncommitted updates, and can
             update & roll back row 1 cleanly after A recovers (no leaked locks)
           * Original connection A immediately re-binds & executes preserved
             prepared statements with text/binary/NULL integer parameters.
  2. Raw wire exact-frame rounds (protocols 3.0 with 4-byte secret and 3.2 with
     32-byte secret):
       - Without BEGIN (idle): single TCP burst of Bind + Execute (barrier) +
         queued Parse/Bind/Execute INSERT + queued Simple Query DELETE + queued
         Close('S', s_sel) + Flush + Sync -> strictly [2, E(57014), Z(I)], zero
         T/D/C/1/3; discarded Execute does NOT advance PgService execution
         generation; queued Parse never registers; preserved statement re-binds
         same portal name and executes cleanly.
       - Without BEGIN (implicit transaction): prior UPDATE v=11 + Flush
         (uncommitted, B sees 10), then in the SAME Sync segment Bind + Execute
         SELECT (barrier -> cancel) + queued INSERT + Sync -> strictly
         [2, E(57014), Z(I)], Sync rolls back prior implicit UPDATE and discards
         queued INSERT; B/A both read initial (1, 10).
       - Explicit transaction (BEGIN + UPDATE v=11): Bind + Execute SELECT
         (barrier -> cancel) + queued Parse/Bind/Execute INSERT + queued Q
         DELETE + queued Close + Sync -> strictly [2, E(57014), Z(E)]; bare Sync
         returns strictly [Z(E)] (Sync does not clear E); Bind+Describe+Execute
         +Sync in E rejects immediately at Bind with strictly [E(25P02), Z(E)]
         (zero BindComplete/RowDescription); Parse in E rejects [E(25P02), Z(E)];
         ROLLBACK (Q in 3.0, Extended Parse/Bind/Execute/Sync in 3.2) returns
         to Z(I); original connection re-binds/executes preserved statement with
         text int4, binary int4, and NULL int4; B sees zero suffix writes.

Usage:
    python3 -E pg_lifecycle_05.py <pg_port> <database> <table>
"""
from __future__ import annotations

import ctypes as c
import ctypes.util
import json
import os
from pathlib import Path
import struct
import sys
import threading
import time
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg16_libpq_common import (  # noqa: E402
    CONNECTION_OK,
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PQTRANS_IDLE,
    PQTRANS_INERROR,
    PQTRANS_INTRANS,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    LibpqClient,
    RawPgWire,
    build_bind,
    build_close,
    build_describe,
    build_execute,
    build_parse,
    observe,
    parse_data_row,
    parse_error_fields,
    parse_row_desc,
)

OID_INT8 = 20
OID_INT4 = 23
OID_VARCHAR = 1043

INITIAL_ROWS_TEXT = [["1", "10", "alpha"], ["2", "20", None]]
ROW2_ONLY_TEXT = [["2", "20", None]]
ROW1_ONLY_TEXT = [["1", "10", "alpha"]]
UPDATED_ROWS_TEXT = [["1", "11", "alpha"], ["2", "20", None]]
PROBE_ROWS_TEXT = [["1", "15", "alpha"], ["2", "20", None]]
INITIAL_WIRE_ROWS = [[b"1", b"10", b"alpha"], [b"2", b"20", None]]
ROW2_WIRE_ROWS = [[b"2", b"20", None]]


class PipelineLibpq:
    """Binds libpq 18 pipeline & status-name entrypoints onto a LibpqClient."""

    def __init__(self, pq: LibpqClient) -> None:
        self.pq = pq
        lib = pq._lib

        self.full_proto = getattr(lib, "PQfullProtocolVersion")
        self.full_proto.restype = c.c_int
        self.full_proto.argtypes = [c.c_void_p]

        self.enter_pipeline = getattr(lib, "PQenterPipelineMode")
        self.enter_pipeline.restype = c.c_int
        self.enter_pipeline.argtypes = [c.c_void_p]

        self.exit_pipeline = getattr(lib, "PQexitPipelineMode")
        self.exit_pipeline.restype = c.c_int
        self.exit_pipeline.argtypes = [c.c_void_p]

        self.pipeline_sync = getattr(lib, "PQpipelineSync")
        self.pipeline_sync.restype = c.c_int
        self.pipeline_sync.argtypes = [c.c_void_p]

        self.send_query_prepared = getattr(lib, "PQsendQueryPrepared")
        self.send_query_prepared.restype = c.c_int
        self.send_query_prepared.argtypes = [
            c.c_void_p,
            c.c_char_p,
            c.c_int,
            c.POINTER(c.c_void_p),
            c.POINTER(c.c_int),
            c.POINTER(c.c_int),
            c.c_int,
        ]

        self.res_status = getattr(lib, "PQresStatus")
        self.res_status.restype = c.c_char_p
        self.res_status.argtypes = [c.c_int]

    def status_name(self, status_code: int) -> str:
        raw = self.res_status(int(status_code))
        return raw.decode("ascii", errors="replace") if raw else ""

    def send_prepared(
        self,
        conn: Any,
        stmt_name: str,
        param_values: list[str | bytes | None],
        param_formats: list[int] | None = None,
        result_format: int = 0,
    ) -> None:
        n, val_ptrs, len_arr, fmt_arr, keepalive = self.pq._pack_params(
            param_values, None, param_formats
        )
        try:
            ok = int(
                self.send_query_prepared(
                    conn,
                    stmt_name.encode("utf-8"),
                    n,
                    val_ptrs,
                    len_arr,
                    fmt_arr,
                    int(result_format),
                )
            )
            assert ok == 1, (
                f"PQsendQueryPrepared({stmt_name}) failed: {self.pq.error_message(conn)}"
            )
        finally:
            del keepalive

    def flush_all(self, conn: Any) -> None:
        deadline = time.monotonic() + 5.0
        while True:
            rc = int(self.pq.PQflush(conn))
            if rc == 0:
                return
            assert rc != -1, f"PQflush failed: {self.pq.error_message(conn)}"
            assert time.monotonic() < deadline, "PQflush timed out"
            time.sleep(0.001)


def resolve_libpq_library() -> str:
    library = os.environ.get("PG_LIBPQ_LIBRARY")
    if not library:
        library = (
            "/opt/homebrew/opt/libpq/lib/libpq.dylib"
            if sys.platform == "darwin"
            else ctypes.util.find_library("pq")
        )
    assert library, "install libpq 18 or set PG_LIBPQ_LIBRARY (no skip)"
    return library


def checkpoint(name: str, *args: Any) -> None:
    parts = ["PG_LIFECYCLE_05_CP", name] + [str(arg) for arg in args]
    print(" ".join(parts), flush=True)
    line = sys.stdin.readline()
    assert line.strip() == "continue", (
        f"unexpected checkpoint reply for {name}: {line!r}"
    )


def assert_select_obs(
    obs: dict[str, Any],
    expected_rows_text: list[list[str | None]],
    label: str,
) -> None:
    assert obs["status"] == PGRES_TUPLES_OK, (label, obs)
    expected_count = len(expected_rows_text)
    assert obs["command"] == f"SELECT {expected_count}", (label, obs)
    assert obs["cmd_tuples"] == str(expected_count), (label, obs)
    assert obs["rows_text"] == expected_rows_text, (label, obs)
    fields = obs["fields"]
    assert len(fields) == 3, (label, fields)
    assert [f["name"] for f in fields] == ["id", "v", "note"], (label, fields)
    assert fields[0]["oid"] == OID_INT4 and fields[0]["size"] == 4, (label, fields[0])
    assert fields[1]["oid"] == OID_INT4 and fields[1]["size"] == 4, (label, fields[1])
    assert fields[2]["oid"] == OID_VARCHAR and fields[2]["size"] == -1, (
        label,
        fields[2],
    )
    assert fields[2]["mod"] == 36, (label, fields[2])


def assert_command_ok(
    obs: dict[str, Any],
    expected_command: str,
    label: str,
    expected_tuples: str | None = None,
) -> None:
    assert obs["status"] == PGRES_COMMAND_OK, (label, obs)
    assert obs["command"] == expected_command, (label, obs)
    if expected_tuples is not None:
        assert obs["cmd_tuples"] == expected_tuples, (label, obs)


def assert_fatal_error(
    obs: dict[str, Any],
    expected_sqlstate: str,
    label: str,
) -> None:
    assert obs["status"] == PGRES_FATAL_ERROR, (label, obs)
    assert obs["errors"]["S"] == "ERROR", (label, obs)
    assert obs["errors"]["C"] == expected_sqlstate, (label, obs)
    assert obs["command"] == "", (label, obs)
    assert obs["rows"] == [], (label, obs)


def connect_libpq(
    pl: PipelineLibpq,
    port: int,
    database: str,
    protocol: str,
) -> Any:
    keys = [
        "host",
        "port",
        "user",
        "dbname",
        "sslmode",
        "gssencmode",
        "connect_timeout",
        "min_protocol_version",
        "max_protocol_version",
    ]
    vals = [
        "127.0.0.1",
        str(port),
        "root",
        database,
        "disable",
        "disable",
        "5",
        protocol,
        protocol,
    ]
    conn = pl.pq.connect_params(keys, vals)
    assert conn and pl.pq.status(conn) == CONNECTION_OK, (
        f"protocol {protocol}: PG connect failed: "
        f"{pl.pq.error_message(conn) if conn else 'NULL'}"
    )
    expected_full = {"3.0": 30000, "3.2": 30002}[protocol]
    actual_full = int(pl.full_proto(conn))
    assert actual_full == expected_full, (
        f"protocol {protocol}: expected PQfullProtocolVersion={expected_full}, "
        f"got {actual_full}"
    )
    assert pl.pq.transaction_status(conn) == PQTRANS_IDLE, (
        f"protocol {protocol}: expected initial idle status 'I'"
    )
    return conn


def rollback_if_in_tx(pq: LibpqClient, conn: Any) -> None:
    if conn is None:
        return
    try:
        if pq.status(conn) == CONNECTION_OK and pq.transaction_status(conn) in (
            PQTRANS_INTRANS,
            PQTRANS_INERROR,
        ):
            res = pq.exec_simple(conn, "ROLLBACK")
            if res:
                observe(pq, res)
    except Exception:
        pass


def verify_rebind_and_execute_int_params(
    pq: LibpqClient,
    conn: Any,
    label: str,
) -> None:
    """Verify preserved prepared statements execute cleanly with text/binary/NULL int4 & int8."""
    # Text int4 parameter ($1 = '1') -> 2 rows (non-NULL + NULL note)
    obs_text = observe(pq, pq.exec_prepared(conn, "s_sel", ["1"], None, [0], 0))
    assert_select_obs(obs_text, INITIAL_ROWS_TEXT, f"{label}:rebind_text_int4")
    assert pq.transaction_status(conn) == PQTRANS_IDLE

    # Binary int4 parameter ($1 = 2i32 big-endian) -> row 2 with NULL note
    obs_bin = observe(
        pq,
        pq.exec_prepared(conn, "s_sel", [struct.pack("!i", 2)], [4], [1], 0),
    )
    assert_select_obs(obs_bin, ROW2_ONLY_TEXT, f"{label}:rebind_binary_int4")
    assert pq.transaction_status(conn) == PQTRANS_IDLE

    # NULL int4 parameter -> 0 rows with full RowDescription metadata
    obs_null = observe(pq, pq.exec_prepared(conn, "s_sel", [None], [0], [0], 0))
    assert_select_obs(obs_null, [], f"{label}:rebind_null_int4")
    assert pq.transaction_status(conn) == PQTRANS_IDLE

    # int8 parameter ($1 = 1) -> row 1
    obs_i8 = observe(pq, pq.exec_prepared(conn, "s_sel_i8", ["1"], None, [0], 0))
    assert_select_obs(obs_i8, ROW1_ONLY_TEXT, f"{label}:rebind_text_int8")
    assert pq.transaction_status(conn) == PQTRANS_IDLE


def run_libpq_pipeline_cancel(
    pl: PipelineLibpq,
    conn_a: Any,
    conn_b: Any,
    pid_a: int,
    pid_b: int,
    select_sql: str,
    protocol: str,
    mode: str,
    queued_id: str,
    queued_val: str,
    expected_tx_status: int,
) -> dict[str, Any]:
    """Run a real libpq 18 pipeline (s_sel + queued s_ins + Sync) and cancel s_sel."""
    pq = pl.pq
    checkpoint("arm_cancel", f"{protocol}_{mode}", pid_a, pid_b)
    cancel_obj = pq.PQgetCancel(conn_a)
    assert cancel_obj, f"{protocol}/{mode}: PQgetCancel returned NULL"
    pipe_state: dict[str, Any] = {"results": [], "error": None}

    def pipeline_worker() -> None:
        entered = False
        try:
            assert int(pl.enter_pipeline(conn_a)) == 1, (
                f"{protocol}/{mode}: PQenterPipelineMode failed: {pq.error_message(conn_a)}"
            )
            entered = True
            # Queue 1: active SELECT (hits ActiveInExecution barrier)
            pl.send_prepared(conn_a, "s_sel", ["1"], [0], 0)
            # Queue 2: write side effect BEFORE Sync (must be discarded!)
            pl.send_prepared(conn_a, "s_ins", [queued_id, queued_val], [0, 0], 0)
            # Queue 3: Sync boundary
            assert int(pl.pipeline_sync(conn_a)) == 1, (
                f"{protocol}/{mode}: PQpipelineSync failed: {pq.error_message(conn_a)}"
            )
            pl.flush_all(conn_a)

            null_streak = 0
            while True:
                res = pq.PQgetResult(conn_a)
                if not res:
                    null_streak += 1
                    assert null_streak < 3, (
                        f"{protocol}/{mode}: unexpected NULL streak before PGRES_PIPELINE_SYNC"
                    )
                    continue
                null_streak = 0
                obs = observe(pq, res)
                status_name = pl.status_name(obs["status"])
                obs["status_name"] = status_name
                pipe_state["results"].append(obs)
                if status_name == "PGRES_PIPELINE_SYNC":
                    break
        except Exception as exc:  # pragma: no cover
            pipe_state["error"] = repr(exc)
        finally:
            if entered:
                try:
                    rc = int(pl.exit_pipeline(conn_a))
                    if rc != 1 and pipe_state["error"] is None:
                        pipe_state["error"] = (
                            f"PQexitPipelineMode returned {rc}: {pq.error_message(conn_a)}"
                        )
                except Exception as exc:  # pragma: no cover
                    if pipe_state["error"] is None:
                        pipe_state["error"] = repr(exc)

    worker = threading.Thread(
        target=pipeline_worker,
        name=f"pg_lifecycle_05_pipe_{protocol}_{mode}",
        daemon=True,
    )
    try:
        worker.start()
        checkpoint("wait_cancel", f"{protocol}_{mode}", pid_a, pid_b)

        # Observer B reads committed initial rows while A is paused at barrier.
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}/{mode}:observer_during_cancel_barrier",
        )
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE

        # Send real CancelRequest via libpq PQcancel over an independent TCP socket.
        errbuf = c.create_string_buffer(256)
        cancel_ok = bool(pq.PQcancel(cancel_obj, errbuf, len(errbuf)))
        cancel_err = errbuf.value.decode("utf-8", errors="replace")
        assert cancel_ok, f"{protocol}/{mode}: PQcancel failed: {cancel_err!r}"

        worker.join(timeout=15.0)
        assert not worker.is_alive(), (
            f"{protocol}/{mode}: cancelled extended pipeline worker hung"
        )
        assert pipe_state["error"] is None, (protocol, mode, pipe_state)
        results = pipe_state["results"]
        assert len(results) == 3, (
            f"{protocol}/{mode}: expected [FATAL(57014), PIPELINE_ABORTED, PIPELINE_SYNC], "
            f"got {results!r}"
        )
        assert_fatal_error(results[0], "57014", f"{protocol}/{mode}:cancel_result")
        assert results[1]["status_name"] == "PGRES_PIPELINE_ABORTED", (
            f"{protocol}/{mode}: queued write must be aborted before Sync: {results[1]!r}"
        )
        assert results[2]["status_name"] == "PGRES_PIPELINE_SYNC", (
            f"{protocol}/{mode}: expected PGRES_PIPELINE_SYNC: {results[2]!r}"
        )
        assert pq.transaction_status(conn_a) == expected_tx_status, (
            f"{protocol}/{mode}: expected tx_status={expected_tx_status}, "
            f"got {pq.transaction_status(conn_a)}"
        )
    finally:
        if worker.is_alive():
            try:
                cleanup_buf = c.create_string_buffer(256)
                pq.PQcancel(cancel_obj, cleanup_buf, len(cleanup_buf))
            except Exception:
                pass
            try:
                checkpoint("after_cancel", f"{protocol}_{mode}", pid_a, pid_b)
            except Exception:
                pass
            worker.join(timeout=5.0)
        pq.PQfreeCancel(cancel_obj)

    checkpoint("after_cancel", f"{protocol}_{mode}", pid_a, pid_b)
    return results[0]


def run_libpq_protocol_round(
    pl: PipelineLibpq,
    port: int,
    database: str,
    table: str,
    protocol: str,
    cases: list[dict[str, Any]],
) -> None:
    pq = pl.pq
    select_all_sql = f"SELECT id, v, note FROM public.{table} ORDER BY id"
    sel_param_sql = f"SELECT id, v, note FROM public.{table} WHERE id >= $1 ORDER BY id"
    sel_i8_sql = f"SELECT id, v, note FROM public.{table} WHERE id = $1::int4"
    upd_param_sql = f"UPDATE public.{table} SET v = $2 WHERE id = $1"
    ins_param_sql = (
        f"INSERT INTO public.{table} (id, v, note) VALUES ($1, $2, 'queued_libpq')"
    )
    probe_upd_sql = f"UPDATE public.{table} SET v = 15 WHERE id = 1"

    conn_a = None
    conn_b = None
    try:
        conn_a = connect_libpq(pl, port, database, protocol)
        conn_b = connect_libpq(pl, port, database, protocol)
        pid_a = pq.backend_pid(conn_a)
        pid_b = pq.backend_pid(conn_b)
        assert pid_a > 0 and pid_b > 0 and pid_a != pid_b, (
            f"protocol {protocol}: invalid PIDs pid_a={pid_a}, pid_b={pid_b}"
        )

        # Prepare parameterized statements using opened integer OIDs (23/20).
        for name, sql, oids in [
            ("s_sel", sel_param_sql, [OID_INT4]),
            ("s_sel_i8", sel_i8_sql, [OID_INT8]),
            ("s_upd", upd_param_sql, [OID_INT4, OID_INT4]),
            ("s_ins", ins_param_sql, [OID_INT4, OID_INT4]),
        ]:
            assert_command_ok(
                observe(pq, pq.prepare(conn_a, name, sql, oids)),
                "",
                f"{protocol}:prepare_{name}",
            )
            assert pq.transaction_status(conn_a) == PQTRANS_IDLE

        # ------------------------------------------------------------------
        # 1a. NO BEGIN: Normal control through ActiveInExecution barrier,
        #     then active pipeline cancel (s_sel + queued s_ins + Sync) -> Z(I)
        #     and re-Bind/Execute recovery on the same connection.
        # ------------------------------------------------------------------
        checkpoint("arm_normal", f"{protocol}_no_begin", pid_a, pid_b)
        normal_state: dict[str, Any] = {"obs": None, "error": None}

        def normal_no_begin_worker() -> None:
            try:
                normal_state["obs"] = observe(
                    pq, pq.exec_prepared(conn_a, "s_sel", ["1"], None, [0], 0)
                )
            except Exception as exc:  # pragma: no cover
                normal_state["error"] = repr(exc)

        w1 = threading.Thread(
            target=normal_no_begin_worker,
            name=f"pg_lifecycle_05_norm_nb_{protocol}",
            daemon=True,
        )
        w1.start()
        try:
            checkpoint("wait_normal", f"{protocol}_no_begin", pid_a, pid_b)
            assert_select_obs(
                observe(pq, pq.exec_simple(conn_b, select_all_sql)),
                INITIAL_ROWS_TEXT,
                f"{protocol}/no_begin:observer_during_normal_barrier",
            )
        finally:
            checkpoint("release_normal", f"{protocol}_no_begin", pid_a)
        w1.join(timeout=15.0)
        assert not w1.is_alive() and normal_state["error"] is None, normal_state
        assert_select_obs(
            normal_state["obs"],
            INITIAL_ROWS_TEXT,
            f"{protocol}/no_begin:normal_control",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE

        cancel_obs_nb = run_libpq_pipeline_cancel(
            pl,
            conn_a,
            conn_b,
            pid_a,
            pid_b,
            select_all_sql,
            protocol,
            "no_begin",
            "3",
            "30",
            PQTRANS_IDLE,
        )

        # Observer B sees zero suffix write (no id=3).
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_all_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}/no_begin:observer_after_cancel",
        )
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE

        # Original connection A re-binds & executes preserved statements cleanly.
        verify_rebind_and_execute_int_params(pq, conn_a, f"{protocol}/no_begin")

        cases.append(
            {
                "case_id": f"libpq_{protocol}_no_begin_extended_cancel_and_recovery",
                "protocol": protocol,
                "pid_a": pid_a,
                "pid_b": pid_b,
                "cancel_sqlstate": cancel_obs_nb["errors"]["C"],
                "post_cancel_tx_status": "I",
                "queued_write_discarded": True,
            }
        )

        # ------------------------------------------------------------------
        # 1b. EXPLICIT TRANSACTION (BEGIN):
        #     Normal control (BEGIN -> prepared UPDATE v=11 -> prepared SELECT
        #     through barrier -> A sees 11 in T, B sees 10 -> ROLLBACK -> I),
        #     then active pipeline cancel (BEGIN -> prepared UPDATE v=11 ->
        #     pipeline [s_sel (cancel), queued s_ins, Sync] -> 57014 & Z(E) ->
        #     follow-up Bind/Execute fails 25P02 & stays E -> ROLLBACK -> I ->
        #     A/B both read (1, 10) and A re-binds/executes cleanly).
        # ------------------------------------------------------------------
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")),
            "BEGIN",
            f"{protocol}/tx:normal_begin",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS
        assert_command_ok(
            observe(pq, pq.exec_prepared(conn_a, "s_upd", ["1", "11"], None, [0, 0], 0)),
            "UPDATE 1",
            f"{protocol}/tx:normal_update",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_all_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}/tx:observer_before_normal_barrier",
        )

        checkpoint("arm_normal", f"{protocol}_tx", pid_a, pid_b)
        tx_norm: dict[str, Any] = {"obs": None, "error": None}

        def normal_tx_worker() -> None:
            try:
                tx_norm["obs"] = observe(
                    pq, pq.exec_prepared(conn_a, "s_sel", ["1"], None, [0], 0)
                )
            except Exception as exc:  # pragma: no cover
                tx_norm["error"] = repr(exc)

        w2 = threading.Thread(
            target=normal_tx_worker,
            name=f"pg_lifecycle_05_norm_tx_{protocol}",
            daemon=True,
        )
        w2.start()
        try:
            checkpoint("wait_normal", f"{protocol}_tx", pid_a, pid_b)
            assert_select_obs(
                observe(pq, pq.exec_simple(conn_b, select_all_sql)),
                INITIAL_ROWS_TEXT,
                f"{protocol}/tx:observer_during_normal_barrier",
            )
        finally:
            checkpoint("release_normal", f"{protocol}_tx", pid_a)
        w2.join(timeout=15.0)
        assert not w2.is_alive() and tx_norm["error"] is None, tx_norm
        assert_select_obs(
            tx_norm["obs"],
            UPDATED_ROWS_TEXT,
            f"{protocol}/tx:normal_control_uncommitted",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}/tx:normal_rollback",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE

        # Now active cancel in explicit transaction.
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")),
            "BEGIN",
            f"{protocol}/tx:cancel_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_prepared(conn_a, "s_upd", ["1", "11"], None, [0, 0], 0)),
            "UPDATE 1",
            f"{protocol}/tx:cancel_update",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS

        cancel_obs_tx = run_libpq_pipeline_cancel(
            pl,
            conn_a,
            conn_b,
            pid_a,
            pid_b,
            select_all_sql,
            protocol,
            "tx",
            "4",
            "40",
            PQTRANS_INERROR,
        )

        # In E state after Sync: Sync did NOT clear E; prepared Bind/Execute rejects 25P02.
        aborted_sel = observe(pq, pq.exec_prepared(conn_a, "s_sel", ["1"], None, [0], 0))
        assert_fatal_error(aborted_sel, "25P02", f"{protocol}/tx:aborted_exec_prepared_sel")
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR

        aborted_ins = observe(
            pq, pq.exec_prepared(conn_a, "s_ins", ["5", "50"], None, [0, 0], 0)
        )
        assert_fatal_error(aborted_ins, "25P02", f"{protocol}/tx:aborted_exec_prepared_ins")
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR

        # Observer B still sees initial (1, 10) while A is in 'E'.
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_all_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}/tx:observer_while_a_in_error",
        )

        # ROLLBACK recovers A to 'I' and discards uncommitted UPDATE v=11.
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}/tx:aborted_rollback",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE

        checkpoint("after_rollback", f"{protocol}_tx", pid_a, pid_b)

        # Original connection A re-binds & executes preserved statements cleanly.
        verify_rebind_and_execute_int_params(pq, conn_a, f"{protocol}/tx")

        # Observer B reads initial rows and verifies no leaked locks on row 1.
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_all_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}/tx:observer_after_rollback",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "BEGIN")),
            "BEGIN",
            f"{protocol}/tx:lock_probe_begin_b",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, probe_upd_sql)),
            "UPDATE 1",
            f"{protocol}/tx:lock_probe_update_b",
            expected_tuples="1",
        )
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_all_sql)),
            PROBE_ROWS_TEXT,
            f"{protocol}/tx:lock_probe_select_b",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}/tx:lock_probe_rollback_b",
        )
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE

        # Cleanly deallocate statements before closing.
        for name in ("s_sel", "s_sel_i8", "s_upd", "s_ins"):
            assert_command_ok(
                observe(pq, pq.exec_simple(conn_a, f"DEALLOCATE {name}")),
                "DEALLOCATE",
                f"{protocol}:deallocate_{name}",
            )

        cases.append(
            {
                "case_id": f"libpq_{protocol}_explicit_tx_extended_cancel_and_recovery",
                "protocol": protocol,
                "pid_a": pid_a,
                "pid_b": pid_b,
                "cancel_sqlstate": cancel_obs_tx["errors"]["C"],
                "post_cancel_tx_status": "E",
                "aborted_select_sqlstate": aborted_sel["errors"]["C"],
                "aborted_insert_sqlstate": aborted_ins["errors"]["C"],
                "post_rollback_tx_status": "I",
                "queued_write_discarded": True,
            }
        )
    finally:
        rollback_if_in_tx(pq, conn_a)
        rollback_if_in_tx(pq, conn_b)
        if conn_a is not None:
            pq.finish(conn_a)
        if conn_b is not None:
            pq.finish(conn_b)

    checkpoint("after_proto_close", f"libpq_{protocol}")


def connect_raw_wire(
    port: int,
    database: str,
    version: int,
    expected_secret_len: int,
) -> tuple[RawPgWire, int, bytes]:
    wire = RawPgWire("127.0.0.1", port, timeout=15.0)
    wire.send_startup(version, [("user", "root"), ("database", database)])
    startup_msgs = wire.read_until_ready()
    assert startup_msgs and startup_msgs[-1] == (b"Z", b"I"), (
        f"raw wire startup failed: {[t for t, _ in startup_msgs]!r}"
    )
    key_bodies = [body for tag, body in startup_msgs if tag == b"K"]
    assert len(key_bodies) == 1, "expected exactly one BackendKeyData frame"
    k_body = key_bodies[0]
    assert len(k_body) == 4 + expected_secret_len, (
        f"expected BackendKeyData body len {4 + expected_secret_len}, got {len(k_body)}"
    )
    (pid,) = struct.unpack("!I", k_body[:4])
    secret = k_body[4:]
    return wire, pid, secret


def raw_wire_assert_initial(wire_b: RawPgWire, select_all_sql: str, label: str) -> None:
    wire_b.send_msg(b"Q", select_all_sql.encode("utf-8") + b"\x00")
    msgs = wire_b.read_until_ready()
    tags = [t for t, _ in msgs]
    assert tags == [b"T", b"D", b"D", b"C", b"Z"], (label, tags)
    rows = [parse_data_row(msgs[1][1]), parse_data_row(msgs[2][1])]
    assert rows == INITIAL_WIRE_ROWS, (label, rows)
    assert msgs[3][1] == b"SELECT 2\x00", (label, msgs[3][1])
    assert msgs[4][1] == b"I", (label, msgs[4][1])


def send_raw_cancel(port: int, pid: int, secret: bytes) -> None:
    cancel_wire = RawPgWire("127.0.0.1", port, timeout=15.0)
    try:
        cancel_wire.send_cancel(pid, secret)
        assert cancel_wire.read_msg() is None, (
            "CancelRequest short connection must close without reply"
        )
    finally:
        cancel_wire.close()


def run_raw_wire_protocol_round(
    port: int,
    database: str,
    table: str,
    protocol: str,
    version: int,
    expected_secret_len: int,
    cases: list[dict[str, Any]],
) -> None:
    """Verify exact extended wire frames on cancel, queued discard, Sync/E, and recovery."""
    select_all_sql = f"SELECT id, v, note FROM public.{table} ORDER BY id"
    sel_param_sql = f"SELECT id, v, note FROM public.{table} WHERE id >= $1 ORDER BY id"
    upd_param_sql = f"UPDATE public.{table} SET v = $2 WHERE id = $1"
    ins_idle_sql = (
        f"INSERT INTO public.{table} (id, v, note) VALUES ($1, $2, 'drop_idle')"
    )
    ins_imp_sql = (
        f"INSERT INTO public.{table} (id, v, note) VALUES ($1, $2, 'drop_imp')"
    )
    ins_tx_sql = (
        f"INSERT INTO public.{table} (id, v, note) VALUES ($1, $2, 'drop_tx')"
    )

    wire_a = None
    wire_b = None
    try:
        wire_a, pid_a, secret_a = connect_raw_wire(
            port, database, version, expected_secret_len
        )
        wire_b, pid_b, _ = connect_raw_wire(
            port, database, version, expected_secret_len
        )
        assert pid_a != pid_b

        # Prepare s_sel and s_upd with explicit int4 OIDs.
        wire_a.send_msg(b"P", build_parse("s_sel", sel_param_sql, [OID_INT4]))
        wire_a.send_msg(b"P", build_parse("s_upd", upd_param_sql, [OID_INT4, OID_INT4]))
        wire_a.send_msg(b"S", b"")
        prep = wire_a.read_until_ready()
        assert prep == [(b"1", b""), (b"1", b""), (b"Z", b"I")], prep

        # ------------------------------------------------------------------
        # 2a-1. No BEGIN (idle): single burst of Bind + Execute (barrier) +
        #       queued Parse/Bind/Execute INSERT + queued Q DELETE + queued
        #       Close('S', s_sel) + Flush + Sync -> strictly [2, E(57014), Z(I)].
        # ------------------------------------------------------------------
        checkpoint("arm_wire_cancel", f"{protocol}_idle", pid_a, pid_b)
        wire_a.send_msg(b"B", build_bind("p_sel", "s_sel", [0], ["1"], [0]))
        wire_a.send_msg(b"E", build_execute("p_sel", 0))
        wire_a.send_msg(b"P", build_parse("s_drop_idle", ins_idle_sql, [OID_INT4, OID_INT4]))
        wire_a.send_msg(b"B", build_bind("p_drop_idle", "s_drop_idle", [0, 0], ["3", "30"], []))
        wire_a.send_msg(b"E", build_execute("p_drop_idle", 0))
        wire_a.send_msg(b"Q", f"DELETE FROM public.{table}".encode("utf-8") + b"\x00")
        wire_a.send_msg(b"C", build_close("S", "s_sel"))
        wire_a.send_msg(b"H", b"")
        wire_a.send_msg(b"S", b"")

        checkpoint("wait_wire_cancel", f"{protocol}_idle", pid_a, pid_b)
        raw_wire_assert_initial(wire_b, select_all_sql, f"wire_{protocol}/idle:during_barrier")
        send_raw_cancel(port, pid_a, secret_a)

        idle_msgs = wire_a.read_until_ready()
        assert [t for t, _ in idle_msgs] == [b"2", b"E", b"Z"], (
            f"wire_{protocol}/idle: expected exact [2, E, Z], got {idle_msgs!r}"
        )
        idle_err = parse_error_fields(idle_msgs[1][1])
        assert idle_err.get("S") == "ERROR" and idle_err.get("V") == "ERROR", idle_err
        assert idle_err.get("C") == "57014", idle_err
        assert idle_msgs[2][1] == b"I", idle_msgs[2][1]

        checkpoint("after_wire_cancel", f"{protocol}_idle", pid_a, pid_b)

        # Queued Parse("s_drop_idle") was discarded -> Describe('S') must return 26000.
        wire_a.send_msg(b"D", build_describe("S", "s_drop_idle"))
        wire_a.send_msg(b"S", b"")
        unk_idle = wire_a.read_until_ready()
        assert [t for t, _ in unk_idle] == [b"E", b"Z"], unk_idle
        assert parse_error_fields(unk_idle[0][1]).get("C") == "26000", unk_idle
        assert unk_idle[1][1] == b"I"

        # Observer B has zero suffix writes.
        raw_wire_assert_initial(wire_b, select_all_sql, f"wire_{protocol}/idle:after_cancel")

        # Original connection re-binds SAME portal name "p_sel" on preserved "s_sel"
        # (proving queued Close('S', "s_sel") was skipped AND "p_sel" was cleared at Sync).
        wire_a.send_msg(b"B", build_bind("p_sel", "s_sel", [0], ["1"], [0]))
        wire_a.send_msg(b"E", build_execute("p_sel", 0))
        wire_a.send_msg(b"S", b"")
        rec_idle = wire_a.read_until_ready()
        assert [t for t, _ in rec_idle] == [b"2", b"D", b"D", b"C", b"Z"], rec_idle
        assert [parse_data_row(rec_idle[1][1]), parse_data_row(rec_idle[2][1])] == INITIAL_WIRE_ROWS
        assert rec_idle[3][1] == b"SELECT 2\x00" and rec_idle[4][1] == b"I"

        # ------------------------------------------------------------------
        # 2a-2. No BEGIN (implicit transaction): prior UPDATE v=11 + Flush
        #       (uncommitted), then in the SAME Sync segment cancelled Execute
        #       + queued INSERT + Sync -> rolls back prior UPDATE & discards INSERT.
        # ------------------------------------------------------------------
        wire_a.send_msg(b"B", build_bind("p_upd", "s_upd", [0, 0], ["1", "11"], []))
        wire_a.send_msg(b"E", build_execute("p_upd", 0))
        wire_a.send_msg(b"H", b"")
        assert wire_a.read_msg() == (b"2", b"")
        assert wire_a.read_msg() == (b"C", b"UPDATE 1\x00")
        raw_wire_assert_initial(wire_b, select_all_sql, f"wire_{protocol}/implicit:before_cancel")

        checkpoint("arm_wire_cancel", f"{protocol}_implicit", pid_a, pid_b)
        wire_a.send_msg(b"B", build_bind("p_sel", "s_sel", [0], ["1"], [0]))
        wire_a.send_msg(b"E", build_execute("p_sel", 0))
        wire_a.send_msg(b"P", build_parse("s_drop_imp", ins_imp_sql, [OID_INT4, OID_INT4]))
        wire_a.send_msg(b"B", build_bind("p_drop_imp", "s_drop_imp", [0, 0], ["6", "60"], []))
        wire_a.send_msg(b"E", build_execute("p_drop_imp", 0))
        wire_a.send_msg(b"S", b"")

        checkpoint("wait_wire_cancel", f"{protocol}_implicit", pid_a, pid_b)
        raw_wire_assert_initial(wire_b, select_all_sql, f"wire_{protocol}/implicit:during_barrier")
        send_raw_cancel(port, pid_a, secret_a)

        imp_msgs = wire_a.read_until_ready()
        assert [t for t, _ in imp_msgs] == [b"2", b"E", b"Z"], (
            f"wire_{protocol}/implicit: expected [2, E, Z], got {imp_msgs!r}"
        )
        assert parse_error_fields(imp_msgs[1][1]).get("C") == "57014", imp_msgs
        assert imp_msgs[2][1] == b"I", imp_msgs[2][1]

        checkpoint("after_wire_cancel", f"{protocol}_implicit", pid_a, pid_b)
        raw_wire_assert_initial(wire_b, select_all_sql, f"wire_{protocol}/implicit:after_cancel")

        # Re-Bind/Execute on wire_a proves prior implicit UPDATE v=11 was rolled back!
        wire_a.send_msg(b"B", build_bind("p_sel", "s_sel", [0], ["1"], [0]))
        wire_a.send_msg(b"E", build_execute("p_sel", 0))
        wire_a.send_msg(b"S", b"")
        rec_imp = wire_a.read_until_ready()
        assert [t for t, _ in rec_imp] == [b"2", b"D", b"D", b"C", b"Z"], rec_imp
        assert [parse_data_row(rec_imp[1][1]), parse_data_row(rec_imp[2][1])] == INITIAL_WIRE_ROWS
        assert rec_imp[3][1] == b"SELECT 2\x00" and rec_imp[4][1] == b"I"

        cases.append(
            {
                "case_id": f"wire_{protocol}_no_begin_idle_and_implicit_cancel_frames",
                "protocol": protocol,
                "pid_a": pid_a,
                "secret_len": expected_secret_len,
                "idle_tags": ["2", "E", "Z"],
                "implicit_tags": ["2", "E", "Z"],
                "cancel_sqlstate": "57014",
                "ready_status": "I",
            }
        )

        # ------------------------------------------------------------------
        # 2b. Explicit transaction (BEGIN + UPDATE v=11):
        #     Cancelled Execute + queued writes + Sync -> [2, E(57014), Z(E)];
        #     bare Sync -> [Z(E)]; Bind+Describe+Execute+Sync -> [E(25P02), Z(E)]
        #     (zero BindComplete/RowDescription); Parse -> [E(25P02), Z(E)];
        #     ROLLBACK (Q in 3.0, Extended P/B/E/S in 3.2) -> Z(I);
        #     re-Bind/Execute with text, binary, NULL int4 succeeds cleanly.
        # ------------------------------------------------------------------
        wire_a.send_msg(b"Q", b"BEGIN\x00")
        assert wire_a.read_until_ready() == [(b"C", b"BEGIN\x00"), (b"Z", b"T")]

        wire_a.send_msg(b"B", build_bind("p_upd_tx", "s_upd", [0, 0], ["1", "11"], []))
        wire_a.send_msg(b"E", build_execute("p_upd_tx", 0))
        wire_a.send_msg(b"S", b"")
        assert wire_a.read_until_ready() == [
            (b"2", b""),
            (b"C", b"UPDATE 1\x00"),
            (b"Z", b"T"),
        ]
        raw_wire_assert_initial(wire_b, select_all_sql, f"wire_{protocol}/tx:before_cancel")

        checkpoint("arm_wire_cancel", f"{protocol}_tx", pid_a, pid_b)
        wire_a.send_msg(b"B", build_bind("p_sel_tx", "s_sel", [0], ["1"], [0]))
        wire_a.send_msg(b"E", build_execute("p_sel_tx", 0))
        wire_a.send_msg(b"P", build_parse("s_drop_tx", ins_tx_sql, [OID_INT4, OID_INT4]))
        wire_a.send_msg(b"B", build_bind("p_drop_tx", "s_drop_tx", [0, 0], ["7", "70"], []))
        wire_a.send_msg(b"E", build_execute("p_drop_tx", 0))
        wire_a.send_msg(b"Q", f"DELETE FROM public.{table}".encode("utf-8") + b"\x00")
        wire_a.send_msg(b"C", build_close("S", "s_sel"))
        wire_a.send_msg(b"S", b"")

        checkpoint("wait_wire_cancel", f"{protocol}_tx", pid_a, pid_b)
        raw_wire_assert_initial(wire_b, select_all_sql, f"wire_{protocol}/tx:during_barrier")
        send_raw_cancel(port, pid_a, secret_a)

        tx_msgs = wire_a.read_until_ready()
        assert [t for t, _ in tx_msgs] == [b"2", b"E", b"Z"], (
            f"wire_{protocol}/tx: expected exact [2, E, Z], got {tx_msgs!r}"
        )
        tx_err = parse_error_fields(tx_msgs[1][1])
        assert tx_err.get("S") == "ERROR" and tx_err.get("V") == "ERROR", tx_err
        assert tx_err.get("C") == "57014", tx_err
        assert tx_msgs[2][1] == b"E", tx_msgs[2][1]

        checkpoint("after_wire_cancel", f"{protocol}_tx", pid_a, pid_b)

        # Bare Sync MUST NOT clear 'E'.
        wire_a.send_msg(b"S", b"")
        assert wire_a.read_until_ready() == [(b"Z", b"E")], (
            f"wire_{protocol}/tx: bare Sync must keep Z(E)"
        )

        # Bind + Describe + Execute + Sync on existing statement in E MUST reject at Bind
        # with strictly [E(25P02), Z(E)] (no BindComplete '2', no RowDescription 'T').
        wire_a.send_msg(b"B", build_bind("p_in_e", "s_sel", [0], ["1"], [0]))
        wire_a.send_msg(b"D", build_describe("P", "p_in_e"))
        wire_a.send_msg(b"E", build_execute("p_in_e", 0))
        wire_a.send_msg(b"S", b"")
        bind_in_e = wire_a.read_until_ready()
        assert [t for t, _ in bind_in_e] == [b"E", b"Z"], (
            f"wire_{protocol}/tx: Bind in E must reject without 2/T: {bind_in_e!r}"
        )
        assert parse_error_fields(bind_in_e[0][1]).get("C") == "25P02", bind_in_e
        assert bind_in_e[1][1] == b"E"

        # Parse in E rejects with [E(25P02), Z(E)].
        wire_a.send_msg(b"P", build_parse("s_in_e", sel_param_sql, [OID_INT4]))
        wire_a.send_msg(b"S", b"")
        parse_in_e = wire_a.read_until_ready()
        assert [t for t, _ in parse_in_e] == [b"E", b"Z"], parse_in_e
        assert parse_error_fields(parse_in_e[0][1]).get("C") == "25P02", parse_in_e
        assert parse_in_e[1][1] == b"E"

        # Queued Parse("s_drop_tx") was discarded -> Describe('S') returns 26000 and stays E.
        wire_a.send_msg(b"D", build_describe("S", "s_drop_tx"))
        wire_a.send_msg(b"S", b"")
        unk_tx = wire_a.read_until_ready()
        assert [t for t, _ in unk_tx] == [b"E", b"Z"], unk_tx
        assert parse_error_fields(unk_tx[0][1]).get("C") == "26000", unk_tx
        assert unk_tx[1][1] == b"E"

        # Observer B still sees initial S0.
        raw_wire_assert_initial(wire_b, select_all_sql, f"wire_{protocol}/tx:while_in_error")

        # ROLLBACK: Simple Q on 3.0, Extended Parse/Bind/Execute/Sync on 3.2.
        if protocol == "3.0":
            wire_a.send_msg(b"Q", b"ROLLBACK\x00")
            assert wire_a.read_until_ready() == [(b"C", b"ROLLBACK\x00"), (b"Z", b"I")]
        else:
            wire_a.send_msg(b"P", build_parse("s_rb", "ROLLBACK", []))
            wire_a.send_msg(b"B", build_bind("p_rb", "s_rb", [], [], []))
            wire_a.send_msg(b"E", build_execute("p_rb", 0))
            wire_a.send_msg(b"S", b"")
            assert wire_a.read_until_ready() == [
                (b"1", b""),
                (b"2", b""),
                (b"C", b"ROLLBACK\x00"),
                (b"Z", b"I"),
            ]

        checkpoint("after_wire_rollback", f"{protocol}_tx", pid_a, pid_b)

        # Re-bind SAME portal name "p_sel_tx" on preserved "s_sel" with text int4 '1'.
        wire_a.send_msg(b"B", build_bind("p_sel_tx", "s_sel", [0], ["1"], [0]))
        wire_a.send_msg(b"D", build_describe("P", "p_sel_tx"))
        wire_a.send_msg(b"E", build_execute("p_sel_tx", 0))
        wire_a.send_msg(b"S", b"")
        rec_tx = wire_a.read_until_ready()
        assert [t for t, _ in rec_tx] == [b"2", b"T", b"D", b"D", b"C", b"Z"], rec_tx
        row_desc = parse_row_desc(rec_tx[1][1])
        assert [c_["name"] for c_ in row_desc] == ["id", "v", "note"], row_desc
        assert [c_["oid"] for c_ in row_desc] == [OID_INT4, OID_INT4, OID_VARCHAR], row_desc
        assert [parse_data_row(rec_tx[2][1]), parse_data_row(rec_tx[3][1])] == INITIAL_WIRE_ROWS
        assert rec_tx[4][1] == b"SELECT 2\x00" and rec_tx[5][1] == b"I"

        # Binary int4 parameter (2) on unnamed portal -> row 2 with NULL note.
        wire_a.send_msg(b"B", build_bind("", "s_sel", [1], [struct.pack("!i", 2)], [0]))
        wire_a.send_msg(b"E", build_execute("", 0))
        wire_a.send_msg(b"S", b"")
        rec_bin = wire_a.read_until_ready()
        assert [t for t, _ in rec_bin] == [b"2", b"D", b"C", b"Z"], rec_bin
        assert [parse_data_row(rec_bin[1][1])] == ROW2_WIRE_ROWS
        assert rec_bin[2][1] == b"SELECT 1\x00" and rec_bin[3][1] == b"I"

        # NULL int4 parameter on unnamed portal -> SELECT 0.
        wire_a.send_msg(b"B", build_bind("", "s_sel", [0], [None], [0]))
        wire_a.send_msg(b"E", build_execute("", 0))
        wire_a.send_msg(b"S", b"")
        rec_null = wire_a.read_until_ready()
        assert [t for t, _ in rec_null] == [b"2", b"C", b"Z"], rec_null
        assert rec_null[1][1] == b"SELECT 0\x00" and rec_null[2][1] == b"I"

        # Observer B still sees initial S0.
        raw_wire_assert_initial(wire_b, select_all_sql, f"wire_{protocol}/tx:after_rollback")

        # Close named statements and terminate cleanly.
        wire_a.send_msg(b"C", build_close("S", "s_sel"))
        wire_a.send_msg(b"C", build_close("S", "s_upd"))
        if protocol == "3.2":
            wire_a.send_msg(b"C", build_close("S", "s_rb"))
        wire_a.send_msg(b"S", b"")
        close_resp = wire_a.read_until_ready()
        assert close_resp[-1] == (b"Z", b"I"), close_resp

        wire_a.send_msg(b"X", b"")
        wire_b.send_msg(b"X", b"")

        cases.append(
            {
                "case_id": f"wire_{protocol}_explicit_tx_cancel_sync_e_rollback_frames",
                "protocol": protocol,
                "pid_a": pid_a,
                "secret_len": expected_secret_len,
                "cancel_tags": ["2", "E", "Z"],
                "cancel_sqlstate": "57014",
                "cancel_ready_status": "E",
                "bare_sync_tags": ["Z(E)"],
                "bind_in_e_tags": ["E", "Z"],
                "bind_in_e_sqlstate": "25P02",
                "rollback_mode": "simple" if protocol == "3.0" else "extended",
                "recovery_ready_status": "I",
            }
        )
    finally:
        if wire_a is not None:
            wire_a.close()
        if wire_b is not None:
            wire_b.close()

    checkpoint("after_proto_close", f"wire_{protocol}")


def main() -> None:
    if len(sys.argv) != 4:
        raise SystemExit("usage: pg_lifecycle_05.py <pg_port> <database> <table>")
    port = int(sys.argv[1])
    database = sys.argv[2]
    table = sys.argv[3]

    lib_path = resolve_libpq_library()
    # Ambient PG* env vars must not pollute the test probe.
    for key in list(os.environ):
        if key.startswith("PG") and key != "PG_LIBPQ_LIBRARY":
            del os.environ[key]

    pq = LibpqClient(library_path=lib_path)
    lib_ver = pq.lib_version()
    assert lib_ver >= 180000, f"libpq 18+ is required, got {lib_ver}"
    pl = PipelineLibpq(pq)

    cases: list[dict[str, Any]] = []
    for protocol in ("3.0", "3.2"):
        run_libpq_protocol_round(pl, port, database, table, protocol, cases)

    for protocol, version, secret_len in (
        ("3.0", PROTOCOL_VERSION_30, 4),
        ("3.2", PROTOCOL_VERSION_32, 32),
    ):
        run_raw_wire_protocol_round(
            port, database, table, protocol, version, secret_len, cases
        )

    summary = {
        "libpq_version": lib_ver,
        "cases": len(cases),
        "unique_cases": len({item["case_id"] for item in cases}),
        "details": cases,
    }
    print(f"PG_LIFECYCLE_05_SUMMARY {json.dumps(summary, sort_keys=True)}", flush=True)


if __name__ == "__main__":
    main()
