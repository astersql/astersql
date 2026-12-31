# Copyright 2026 AsterSQL.
"""Task 3 (pg_lifecycle_03): Real libpq 18 Simple Query active cancellation probe.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections (plus a raw wire 3.2
frame-exact check) against AsterSQL's canonical shared execution barrier:
  1. Normal control SELECT on a real table (normal value + NULL + column OIDs)
     released through the active execution barrier without cancellation.
  2. Active Simple Query (no BEGIN) cancelled via real libpq PQgetCancel/PQcancel
     while deterministically paused inside canonical ConcreteSession execution:
     expects SQLSTATE 57014, no successful CommandComplete, ReadyForQuery('I'),
     unaffected observer connection B, and clean next SELECT recovery on A.
  3. Wire-level exact frame verification on 3.2 confirming [E(57014), Z(I)] with
     zero RowDescription/DataRow/CommandComplete frames on cancel, followed by
     [T, D, D, C(SELECT 2), Z(I)] on the next Simple Query.

Usage:
    python3 -E pg_lifecycle_03.py <pg_port> <database> <table>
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
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PQTRANS_IDLE,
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
EXPECTED_ROWS_TEXT = [["1", "10", "alpha"], ["2", "20", None]]
EXPECTED_WIRE_ROWS = [[b"1", b"10", b"alpha"], [b"2", b"20", None]]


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
    parts = ["PG_LIFECYCLE_03_CP", name] + [str(arg) for arg in args]
    print(" ".join(parts), flush=True)
    line = sys.stdin.readline()
    assert line.strip() == "continue", (
        f"unexpected checkpoint reply for {name}: {line!r}"
    )


def assert_expected_select_obs(obs: dict[str, Any], label: str) -> None:
    assert obs["status"] == PGRES_TUPLES_OK, (label, obs)
    assert obs["command"] == "SELECT 2", (label, obs)
    assert obs["cmd_tuples"] == "2", (label, obs)
    assert obs["rows_text"] == EXPECTED_ROWS_TEXT, (label, obs)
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


def run_libpq_protocol_round(
    pq: LibpqClient,
    full_proto_fn: Any,
    port: int,
    database: str,
    table: str,
    protocol: str,
    cases: list[dict[str, Any]],
) -> None:
    query_sql = f"SELECT id, v, note FROM public.{table} ORDER BY id"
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
        # 1. Normal control: real SELECT enters shared execution barrier and
        #    completes cleanly when released without cancellation.
        # ------------------------------------------------------------------
        checkpoint("arm_normal", protocol, pid_a, pid_b)
        normal_state: dict[str, Any] = {"obs": None, "error": None}

        def normal_worker() -> None:
            try:
                normal_state["obs"] = observe(pq, pq.exec_simple(conn_a, query_sql))
            except Exception as exc:  # pragma: no cover
                normal_state["error"] = repr(exc)

        worker = threading.Thread(
            target=normal_worker,
            name=f"pg_lifecycle_03_normal_{protocol}",
            daemon=True,
        )
        worker.start()
        try:
            checkpoint("wait_normal", protocol, pid_a, pid_b)
            # Independent PG observer B must read real rows while A is paused.
            obs_b_normal = observe(pq, pq.exec_simple(conn_b, query_sql))
            assert_expected_select_obs(obs_b_normal, f"{protocol}:observer_during_normal")
            assert pq.transaction_status(conn_b) == PQTRANS_IDLE
        finally:
            checkpoint("release_normal", protocol, pid_a)

        worker.join(timeout=15.0)
        assert not worker.is_alive(), f"{protocol}: normal control worker hung"
        assert normal_state["error"] is None, (protocol, normal_state)
        assert_expected_select_obs(normal_state["obs"], f"{protocol}:normal_control")
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE
        cases.append(
            {
                "case_id": f"libpq_{protocol}_normal_control",
                "protocol": protocol,
                "pid_a": pid_a,
                "pid_b": pid_b,
                "status": "ok",
                "tx_status": "I",
                "rows": 2,
            }
        )

        # ------------------------------------------------------------------
        # 2. Active Simple Query cancel hit (no BEGIN): real libpq PQgetCancel
        #    + PQcancel over an independent TCP connection wakes the barrier
        #    and cancels the active query with 57014, no successful C, Z(I).
        # ------------------------------------------------------------------
        checkpoint("arm_cancel", protocol, pid_a, pid_b)
        cancel_obj = pq.PQgetCancel(conn_a)
        assert cancel_obj, f"{protocol}: PQgetCancel returned NULL"
        cancel_state: dict[str, Any] = {"obs": None, "error": None}

        def cancel_worker() -> None:
            try:
                cancel_state["obs"] = observe(pq, pq.exec_simple(conn_a, query_sql))
            except Exception as exc:  # pragma: no cover
                cancel_state["error"] = repr(exc)

        cancel_thread = threading.Thread(
            target=cancel_worker,
            name=f"pg_lifecycle_03_cancel_{protocol}",
            daemon=True,
        )
        try:
            cancel_thread.start()
            checkpoint("wait_cancel", protocol, pid_a, pid_b)

            # Observer B reads real table cleanly while A is paused in execution.
            obs_b_during = observe(pq, pq.exec_simple(conn_b, query_sql))
            assert_expected_select_obs(obs_b_during, f"{protocol}:observer_during_cancel")
            assert pq.transaction_status(conn_b) == PQTRANS_IDLE

            # Issue real CancelRequest via libpq PQcancel (independent TCP socket).
            errbuf = c.create_string_buffer(256)
            cancel_ok = bool(pq.PQcancel(cancel_obj, errbuf, len(errbuf)))
            cancel_err = errbuf.value.decode("utf-8", errors="replace")
            assert cancel_ok, f"{protocol}: PQcancel failed: {cancel_err!r}"

            # Barrier wakes purely from real SQLKiller propagation (not released).
            cancel_thread.join(timeout=15.0)
            assert not cancel_thread.is_alive(), (
                f"{protocol}: cancelled Simple Query worker hung without waking"
            )
            assert cancel_state["error"] is None, (protocol, cancel_state)
            obs_cancelled = cancel_state["obs"]
            assert obs_cancelled is not None, (protocol, cancel_state)
            assert obs_cancelled["status"] == PGRES_FATAL_ERROR, (
                f"{protocol}: expected PGRES_FATAL_ERROR after cancel, got {obs_cancelled!r}"
            )
            assert obs_cancelled["errors"]["C"] == "57014", (protocol, obs_cancelled)
            assert obs_cancelled["errors"]["S"] == "ERROR", (protocol, obs_cancelled)
            assert obs_cancelled["command"] == "", (
                f"{protocol}: cancelled query must not emit CommandComplete: {obs_cancelled!r}"
            )
            assert obs_cancelled["rows"] == [], (protocol, obs_cancelled)
            assert pq.transaction_status(conn_a) == PQTRANS_IDLE, (
                f"{protocol}: expected ReadyForQuery('I') after non-tx cancel"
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

        # Next SELECT on the SAME connection A must succeed with real values + NULL.
        obs_recovery = observe(pq, pq.exec_simple(conn_a, query_sql))
        assert_expected_select_obs(obs_recovery, f"{protocol}:recovery_select")
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE

        # Observer B also continues cleanly after A's cancellation.
        obs_b_after = observe(pq, pq.exec_simple(conn_b, query_sql))
        assert_expected_select_obs(obs_b_after, f"{protocol}:observer_after_cancel")
        assert pq.transaction_status(conn_b) == PQTRANS_IDLE

        cases.append(
            {
                "case_id": f"libpq_{protocol}_active_cancel_and_recovery",
                "protocol": protocol,
                "pid_a": pid_a,
                "pid_b": pid_b,
                "cancel_sqlstate": obs_cancelled["errors"]["C"],
                "post_cancel_tx_status": "I",
                "recovery_rows": 2,
            }
        )
    finally:
        if conn_a is not None:
            pq.finish(conn_a)
        if conn_b is not None:
            pq.finish(conn_b)

    checkpoint("after_proto_close", protocol)


def run_raw_wire_exact_frame_round(
    port: int,
    database: str,
    table: str,
    cases: list[dict[str, Any]],
) -> None:
    """Verify exact backend wire frames on cancel: [E(57014), Z(I)], zero T/D/C."""
    query_sql = f"SELECT id, v, note FROM public.{table} ORDER BY id"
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

        checkpoint("arm_wire_cancel", pid_w)
        wire.send_msg(b"Q", query_sql.encode("utf-8") + b"\x00")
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

        # Main connection must emit strictly [E(57014), Z(I)] with zero T/D/C.
        cancel_msgs = wire.read_until_ready()
        cancel_tags = [tag for tag, _ in cancel_msgs]
        assert cancel_tags == [b"E", b"Z"], (
            f"expected exact wire sequence [E, Z] with no T/D/C, got {cancel_tags!r}"
        )
        err_fields = parse_error_fields(cancel_msgs[0][1])
        assert err_fields.get("S") == "ERROR", err_fields
        assert err_fields.get("V") == "ERROR", err_fields
        assert err_fields.get("C") == "57014", err_fields
        assert cancel_msgs[1][1] == b"I", f"expected Z(I), got {cancel_msgs[1][1]!r}"

        checkpoint("after_wire_cancel", pid_w)

        # Next Simple Query on the same connection returns real rows + NULL.
        wire.send_msg(b"Q", query_sql.encode("utf-8") + b"\x00")
        next_msgs = wire.read_until_ready()
        next_tags = [tag for tag, _ in next_msgs]
        assert next_tags == [b"T", b"D", b"D", b"C", b"Z"], (
            f"expected [T, D, D, C, Z] on recovery query, got {next_tags!r}"
        )
        row_desc = parse_row_desc(next_msgs[0][1])
        assert [col["name"] for col in row_desc] == ["id", "v", "note"], row_desc
        assert [col["oid"] for col in row_desc] == [OID_INT4, OID_INT4, OID_VARCHAR], row_desc
        rows = [parse_data_row(next_msgs[1][1]), parse_data_row(next_msgs[2][1])]
        assert rows == EXPECTED_WIRE_ROWS, rows
        assert next_msgs[3][1] == b"SELECT 2\x00", next_msgs[3][1]
        assert next_msgs[4][1] == b"I", next_msgs[4][1]

        wire.send_msg(b"X", b"")
        cases.append(
            {
                "case_id": "wire_3.2_exact_cancel_frames_and_recovery",
                "protocol": "3.2",
                "pid": pid_w,
                "secret_len": secret_len,
                "cancel_tags": ["E", "Z"],
                "cancel_sqlstate": err_fields["C"],
                "ready_status": "I",
                "recovery_tags": ["T", "D", "D", "C", "Z"],
            }
        )
    finally:
        wire.close()


def main() -> None:
    if len(sys.argv) != 4:
        raise SystemExit("usage: pg_lifecycle_03.py <pg_port> <database> <table>")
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

    run_raw_wire_exact_frame_round(port, database, table, cases)

    summary = {
        "libpq_version": lib_ver,
        "cases": len(cases),
        "unique_cases": len({item["case_id"] for item in cases}),
        "details": cases,
    }
    print(f"PG_LIFECYCLE_03_SUMMARY {json.dumps(summary, sort_keys=True)}", flush=True)


if __name__ == "__main__":
    main()
