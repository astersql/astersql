# Copyright 2026 AsterSQL.
"""Task 4 (pg_lifecycle_04): Explicit transaction active cancel and rollback recovery.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections (plus a raw wire 3.2
exact-frame check) against AsterSQL's canonical shared execution barrier:
  1. Normal control in an explicit transaction: A runs BEGIN, UPDATE L SET v=11
     WHERE id=1, then SELECT paused at the real ActiveInExecution barrier and
     released without cancel: A sees uncommitted (1, 11, 'alpha') and (2, 20, NULL)
     in 'T', while observer B sees committed (1, 10, 'alpha') and (2, 20, NULL);
     ROLLBACK returns A to 'I' and restores initial (1, 10) for A and B.
  2. Explicit transaction cancel hit: A runs BEGIN, UPDATE L SET v=11 WHERE id=1,
     then SELECT paused at the real ActiveInExecution barrier is cancelled via
     real libpq PQgetCancel/PQcancel over an independent TCP socket:
       - Cancelled SELECT returns SQLSTATE 57014, no CommandComplete/rows, Z('E')
       - Subsequent SELECT and UPDATE in aborted transaction return 25P02, Z('E')
       - ROLLBACK succeeds with CommandComplete('ROLLBACK'), Z('I')
       - A and B both read back initial (1, 10, 'alpha') and (2, 20, NULL) with
         full column metadata, and B can immediately update & roll back row 1
         (proving A's rolled-back write released its transaction state/locks).
  3. Raw wire 3.2 exact-frame check confirming:
       - BEGIN -> [C(BEGIN), Z(T)]
       - UPDATE -> [C(UPDATE 1), Z(T)]
       - Cancelled SELECT -> strictly [E(57014), Z(E)] with zero T/D/C
       - Subsequent SELECT -> strictly [E(25P02), Z(E)] with zero T/D/C
       - ROLLBACK -> strictly [C(ROLLBACK), Z(I)]
       - Recovery SELECT -> [T, D, D, C(SELECT 2), Z(I)] with initial (1, 10).

Usage:
    python3 -E pg_lifecycle_04.py <pg_port> <database> <table>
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
    PROTOCOL_VERSION_32,
    LibpqClient,
    RawPgWire,
    observe,
    parse_data_row,
    parse_error_fields,
    parse_row_desc,
)

OID_INT4 = 23
OID_VARCHAR = 1043
INITIAL_ROWS_TEXT = [["1", "10", "alpha"], ["2", "20", None]]
UPDATED_ROWS_TEXT = [["1", "11", "alpha"], ["2", "20", None]]
PROBE_ROWS_TEXT = [["1", "15", "alpha"], ["2", "20", None]]
INITIAL_WIRE_ROWS = [[b"1", b"10", b"alpha"], [b"2", b"20", None]]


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
    parts = ["PG_LIFECYCLE_04_CP", name] + [str(arg) for arg in args]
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
    assert obs["command"] == "SELECT 2", (label, obs)
    assert obs["cmd_tuples"] == "2", (label, obs)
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
    pq: LibpqClient,
    full_proto_fn: Any,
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
    conn = pq.connect_params(keys, vals)
    assert conn and pq.status(conn) == CONNECTION_OK, (
        f"protocol {protocol}: PG connect failed: "
        f"{pq.error_message(conn) if conn else 'NULL'}"
    )
    expected_full = {"3.0": 30000, "3.2": 30002}[protocol]
    actual_full = int(full_proto_fn(conn))
    assert actual_full == expected_full, (
        f"protocol {protocol}: expected PQfullProtocolVersion={expected_full}, "
        f"got {actual_full}"
    )
    assert pq.transaction_status(conn) == PQTRANS_IDLE, (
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


def run_libpq_protocol_round(
    pq: LibpqClient,
    full_proto_fn: Any,
    port: int,
    database: str,
    table: str,
    protocol: str,
    cases: list[dict[str, Any]],
) -> None:
    select_sql = f"SELECT id, v, note FROM public.{table} ORDER BY id"
    update_sql = f"UPDATE public.{table} SET v = 11 WHERE id = 1"
    update_aborted_sql = f"UPDATE public.{table} SET v = 12 WHERE id = 1"
    update_probe_sql = f"UPDATE public.{table} SET v = 15 WHERE id = 1"

    conn_a = None
    conn_b = None
    try:
        conn_a = connect_libpq(pq, full_proto_fn, port, database, protocol)
        conn_b = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_a = pq.backend_pid(conn_a)
        pid_b = pq.backend_pid(conn_b)
        assert pid_a > 0 and pid_b > 0 and pid_a != pid_b, (
            f"protocol {protocol}: invalid PIDs pid_a={pid_a}, pid_b={pid_b}"
        )

        # ------------------------------------------------------------------
        # 1. Normal control (no cancel): A BEGIN -> UPDATE v=11 -> SELECT
        #    through ActiveInExecution barrier -> A sees (1, 11) in 'T',
        #    B never sees uncommitted write -> ROLLBACK restores (1, 10).
        # ------------------------------------------------------------------
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")),
            "BEGIN",
            f"{protocol}:normal_begin",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS

        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, update_sql)),
            "UPDATE 1",
            f"{protocol}:normal_update",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS

        # B must not see A's uncommitted write before the barrier.
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:observer_before_normal_barrier",
        )
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE

        checkpoint("arm_normal", protocol, pid_a, pid_b)
        normal_state: dict[str, Any] = {"obs": None, "error": None}

        def normal_worker() -> None:
            try:
                normal_state["obs"] = observe(pq, pq.exec_simple(conn_a, select_sql))
            except Exception as exc:  # pragma: no cover
                normal_state["error"] = repr(exc)

        worker = threading.Thread(
            target=normal_worker,
            name=f"pg_lifecycle_04_normal_{protocol}",
            daemon=True,
        )
        worker.start()
        try:
            checkpoint("wait_normal", protocol, pid_a, pid_b)
            # While A's SELECT is paused at barrier, B still sees committed (1, 10).
            assert_select_obs(
                observe(pq, pq.exec_simple(conn_b, select_sql)),
                INITIAL_ROWS_TEXT,
                f"{protocol}:observer_during_normal_barrier",
            )
            assert pq.transaction_status(conn_b) == PQTRANS_IDLE
        finally:
            checkpoint("release_normal", protocol, pid_a)

        worker.join(timeout=15.0)
        assert not worker.is_alive(), f"{protocol}: normal control worker hung"
        assert normal_state["error"] is None, (protocol, normal_state)
        assert_select_obs(
            normal_state["obs"],
            UPDATED_ROWS_TEXT,
            f"{protocol}:normal_control_select_uncommitted",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS

        # Even after A's SELECT finishes, B still does not see A's uncommitted write.
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:observer_after_normal_select",
        )
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE

        # Roll back normal control transaction cleanly back to (1, 10).
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:normal_rollback",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_a, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:normal_after_rollback_a",
        )
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:normal_after_rollback_b",
        )

        cases.append(
            {
                "case_id": f"libpq_{protocol}_tx_normal_control",
                "protocol": protocol,
                "pid_a": pid_a,
                "pid_b": pid_b,
                "a_saw_uncommitted_v": "11",
                "b_saw_committed_v": "10",
                "post_rollback_tx_status": "I",
            }
        )

        # ------------------------------------------------------------------
        # 2. Active explicit-tx SELECT cancel:
        #    A BEGIN -> UPDATE v=11 -> SELECT cancelled at ActiveInExecution
        #    barrier -> 57014 & E -> subsequent SELECT/UPDATE 25P02 & E ->
        #    ROLLBACK & I -> A/B/MySQL all read back initial (1, 10).
        # ------------------------------------------------------------------
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")),
            "BEGIN",
            f"{protocol}:cancel_begin",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS

        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, update_sql)),
            "UPDATE 1",
            f"{protocol}:cancel_update",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS

        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:observer_before_cancel_barrier",
        )
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE

        checkpoint("arm_cancel", protocol, pid_a, pid_b)
        cancel_obj = pq.PQgetCancel(conn_a)
        assert cancel_obj, f"{protocol}: PQgetCancel returned NULL"
        cancel_state: dict[str, Any] = {"obs": None, "error": None}

        def cancel_worker() -> None:
            try:
                cancel_state["obs"] = observe(pq, pq.exec_simple(conn_a, select_sql))
            except Exception as exc:  # pragma: no cover
                cancel_state["error"] = repr(exc)

        cancel_thread = threading.Thread(
            target=cancel_worker,
            name=f"pg_lifecycle_04_cancel_{protocol}",
            daemon=True,
        )
        try:
            cancel_thread.start()
            checkpoint("wait_cancel", protocol, pid_a, pid_b)

            # Observer B reads committed (1, 10) cleanly while A is paused.
            assert_select_obs(
                observe(pq, pq.exec_simple(conn_b, select_sql)),
                INITIAL_ROWS_TEXT,
                f"{protocol}:observer_during_cancel_barrier",
            )
            assert pq.transaction_status(conn_b) == PQTRANS_IDLE

            # Send real CancelRequest via libpq PQcancel.
            errbuf = c.create_string_buffer(256)
            cancel_ok = bool(pq.PQcancel(cancel_obj, errbuf, len(errbuf)))
            cancel_err = errbuf.value.decode("utf-8", errors="replace")
            assert cancel_ok, f"{protocol}: PQcancel failed: {cancel_err!r}"

            # Barrier wakes purely from real SQLKiller propagation.
            cancel_thread.join(timeout=15.0)
            assert not cancel_thread.is_alive(), (
                f"{protocol}: cancelled tx SELECT worker hung without waking"
            )
            assert cancel_state["error"] is None, (protocol, cancel_state)
            obs_cancelled = cancel_state["obs"]
            assert obs_cancelled is not None, (protocol, cancel_state)
            assert_fatal_error(obs_cancelled, "57014", f"{protocol}:tx_select_cancel")
            assert pq.transaction_status(conn_a) == PQTRANS_INERROR, (
                f"{protocol}: expected ReadyForQuery('E') after explicit-tx cancel, "
                f"got status={pq.transaction_status(conn_a)}"
            )
        finally:
            if cancel_thread.is_alive():
                try:
                    cleanup_buf = c.create_string_buffer(256)
                    pq.PQcancel(cancel_obj, cleanup_buf, len(cleanup_buf))
                except Exception:
                    pass
                try:
                    checkpoint("after_cancel", protocol, pid_a, pid_b)
                except Exception:
                    pass
                cancel_thread.join(timeout=5.0)
            pq.PQfreeCancel(cancel_obj)

        checkpoint("after_cancel", protocol, pid_a, pid_b)

        # Aborted transaction rejects subsequent SELECT and UPDATE with 25P02 -> E.
        obs_25p02_select = observe(pq, pq.exec_simple(conn_a, select_sql))
        assert_fatal_error(obs_25p02_select, "25P02", f"{protocol}:aborted_select")
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR

        obs_25p02_update = observe(pq, pq.exec_simple(conn_a, update_aborted_sql))
        assert_fatal_error(obs_25p02_update, "25P02", f"{protocol}:aborted_update")
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR

        # Observer B still sees committed (1, 10) while A is in 'E'.
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:observer_while_a_in_error",
        )
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE

        # ROLLBACK ends the aborted transaction and returns to 'I'.
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:aborted_rollback",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE

        checkpoint("after_rollback", protocol, pid_a, pid_b)

        # Both A and B read back initial (1, 10, 'alpha') and (2, 20, NULL).
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_a, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:recovery_select_a",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE

        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:recovery_select_b",
        )
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE

        # Verify A's rolled-back UPDATE did not leak row locks: B can update row 1
        # in its own transaction and roll back cleanly.
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "BEGIN")),
            "BEGIN",
            f"{protocol}:lock_probe_begin_b",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, update_probe_sql)),
            "UPDATE 1",
            f"{protocol}:lock_probe_update_b",
            expected_tuples="1",
        )
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_sql)),
            PROBE_ROWS_TEXT,
            f"{protocol}:lock_probe_select_b",
        )
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_a, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:lock_probe_isolation_a",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:lock_probe_rollback_b",
        )
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE
        assert_select_obs(
            observe(pq, pq.exec_simple(conn_b, select_sql)),
            INITIAL_ROWS_TEXT,
            f"{protocol}:lock_probe_after_rollback_b",
        )

        cases.append(
            {
                "case_id": f"libpq_{protocol}_tx_cancel_25p02_rollback_recovery",
                "protocol": protocol,
                "pid_a": pid_a,
                "pid_b": pid_b,
                "cancel_sqlstate": obs_cancelled["errors"]["C"],
                "post_cancel_tx_status": "E",
                "aborted_select_sqlstate": obs_25p02_select["errors"]["C"],
                "aborted_update_sqlstate": obs_25p02_update["errors"]["C"],
                "post_rollback_tx_status": "I",
                "recovered_v": "10",
            }
        )
    finally:
        rollback_if_in_tx(pq, conn_a)
        rollback_if_in_tx(pq, conn_b)
        if conn_a is not None:
            pq.finish(conn_a)
        if conn_b is not None:
            pq.finish(conn_b)

    checkpoint("after_proto_close", protocol)


def run_raw_wire_tx_cancel_round(
    port: int,
    database: str,
    table: str,
    cases: list[dict[str, Any]],
) -> None:
    """Verify exact 3.2 wire frames: [E(57014), Z(E)] -> [E(25P02), Z(E)] -> [C(ROLLBACK), Z(I)]."""
    select_sql = f"SELECT id, v, note FROM public.{table} ORDER BY id"
    update_sql = f"UPDATE public.{table} SET v = 11 WHERE id = 1"

    wire = RawPgWire("127.0.0.1", port, timeout=15.0)
    try:
        wire.send_startup(
            PROTOCOL_VERSION_32,
            [("user", "root"), ("database", database)],
        )
        startup_msgs = wire.read_until_ready()
        assert startup_msgs and startup_msgs[-1] == (b"Z", b"I"), (
            f"raw wire startup failed: {[t for t, _ in startup_msgs]!r}"
        )
        key_bodies = [body for tag, body in startup_msgs if tag == b"K"]
        assert len(key_bodies) == 1, "expected exactly one BackendKeyData frame"
        k_body = key_bodies[0]
        assert len(k_body) == 36, f"expected 3.2 BackendKeyData body len 36, got {len(k_body)}"
        (pid_w,) = struct.unpack("!I", k_body[:4])
        secret_w = k_body[4:]
        secret_len = len(secret_w)
        assert secret_len == 32

        # BEGIN -> [C(BEGIN), Z(T)]
        wire.send_msg(b"Q", b"BEGIN\x00")
        begin_msgs = wire.read_until_ready()
        assert begin_msgs == [(b"C", b"BEGIN\x00"), (b"Z", b"T")], begin_msgs

        # UPDATE -> [C(UPDATE 1), Z(T)]
        wire.send_msg(b"Q", update_sql.encode("utf-8") + b"\x00")
        upd_msgs = wire.read_until_ready()
        assert upd_msgs == [(b"C", b"UPDATE 1\x00"), (b"Z", b"T")], upd_msgs

        # Arm ActiveInExecution barrier and send SELECT.
        checkpoint("arm_wire_cancel", pid_w)
        wire.send_msg(b"Q", select_sql.encode("utf-8") + b"\x00")
        checkpoint("wait_wire_cancel", pid_w)

        # Send real CancelRequest on an independent short TCP socket (no reply).
        cancel_wire = RawPgWire("127.0.0.1", port, timeout=15.0)
        try:
            cancel_wire.send_cancel(pid_w, secret_w)
            assert cancel_wire.read_msg() is None, (
                "CancelRequest short connection must close without reply"
            )
        finally:
            cancel_wire.close()

        # Main connection must emit strictly [E(57014), Z(E)] with zero T/D/C.
        cancel_msgs = wire.read_until_ready()
        cancel_tags = [tag for tag, _ in cancel_msgs]
        assert cancel_tags == [b"E", b"Z"], (
            f"expected exact wire sequence [E, Z] with no T/D/C, got {cancel_tags!r}"
        )
        err_fields = parse_error_fields(cancel_msgs[0][1])
        assert err_fields.get("S") == "ERROR", err_fields
        assert err_fields.get("V") == "ERROR", err_fields
        assert err_fields.get("C") == "57014", err_fields
        assert cancel_msgs[1][1] == b"E", f"expected Z(E), got {cancel_msgs[1][1]!r}"

        checkpoint("after_wire_cancel", pid_w)

        # Subsequent SELECT in aborted transaction -> strictly [E(25P02), Z(E)].
        wire.send_msg(b"Q", select_sql.encode("utf-8") + b"\x00")
        aborted_msgs = wire.read_until_ready()
        aborted_tags = [tag for tag, _ in aborted_msgs]
        assert aborted_tags == [b"E", b"Z"], (
            f"expected exact [E, Z] for 25P02, got {aborted_tags!r}"
        )
        aborted_fields = parse_error_fields(aborted_msgs[0][1])
        assert aborted_fields.get("S") == "ERROR", aborted_fields
        assert aborted_fields.get("V") == "ERROR", aborted_fields
        assert aborted_fields.get("C") == "25P02", aborted_fields
        assert aborted_msgs[1][1] == b"E", f"expected Z(E), got {aborted_msgs[1][1]!r}"

        # ROLLBACK -> strictly [C(ROLLBACK), Z(I)].
        wire.send_msg(b"Q", b"ROLLBACK\x00")
        rb_msgs = wire.read_until_ready()
        assert rb_msgs == [(b"C", b"ROLLBACK\x00"), (b"Z", b"I")], rb_msgs

        checkpoint("after_wire_rollback", pid_w)

        # Recovery SELECT -> [T, D, D, C(SELECT 2), Z(I)] reading initial (1, 10).
        wire.send_msg(b"Q", select_sql.encode("utf-8") + b"\x00")
        next_msgs = wire.read_until_ready()
        next_tags = [tag for tag, _ in next_msgs]
        assert next_tags == [b"T", b"D", b"D", b"C", b"Z"], (
            f"expected [T, D, D, C, Z] on recovery query, got {next_tags!r}"
        )
        row_desc = parse_row_desc(next_msgs[0][1])
        assert [col["name"] for col in row_desc] == ["id", "v", "note"], row_desc
        assert [col["oid"] for col in row_desc] == [OID_INT4, OID_INT4, OID_VARCHAR], row_desc
        rows = [parse_data_row(next_msgs[1][1]), parse_data_row(next_msgs[2][1])]
        assert rows == INITIAL_WIRE_ROWS, rows
        assert next_msgs[3][1] == b"SELECT 2\x00", next_msgs[3][1]
        assert next_msgs[4][1] == b"I", next_msgs[4][1]

        wire.send_msg(b"X", b"")
        cases.append(
            {
                "case_id": "wire_3.2_exact_tx_cancel_25p02_rollback_frames",
                "protocol": "3.2",
                "pid": pid_w,
                "secret_len": secret_len,
                "cancel_tags": ["E", "Z"],
                "cancel_sqlstate": err_fields["C"],
                "cancel_ready_status": "E",
                "aborted_tags": ["E", "Z"],
                "aborted_sqlstate": aborted_fields["C"],
                "rollback_ready_status": "I",
                "recovery_tags": ["T", "D", "D", "C", "Z"],
            }
        )
    finally:
        wire.close()


def main() -> None:
    if len(sys.argv) != 4:
        raise SystemExit("usage: pg_lifecycle_04.py <pg_port> <database> <table>")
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

    full_proto_fn = getattr(pq._lib, "PQfullProtocolVersion")
    full_proto_fn.restype = c.c_int
    full_proto_fn.argtypes = [c.c_void_p]

    cases: list[dict[str, Any]] = []
    for protocol in ("3.0", "3.2"):
        run_libpq_protocol_round(
            pq, full_proto_fn, port, database, table, protocol, cases
        )

    run_raw_wire_tx_cancel_round(port, database, table, cases)

    summary = {
        "libpq_version": lib_ver,
        "cases": len(cases),
        "unique_cases": len({item["case_id"] for item in cases}),
        "details": cases,
    }
    print(f"PG_LIFECYCLE_04_SUMMARY {json.dumps(summary, sort_keys=True)}", flush=True)


if __name__ == "__main__":
    main()
