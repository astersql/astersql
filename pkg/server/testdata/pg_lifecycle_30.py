# Copyright 2026 AsterSQL.
"""Task 30 (pg_lifecycle_30): Large-result real materialization-stage cancel & EOF probe.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections against AsterSQL's
independent mid-materialization barrier (`DuringRowsMaterialization`):
  1. Normal control: A runs SELECT over all 96 large rows (each 8 KiB payload),
     pauses mid-materialization at 24 rows, releases without interruption, and
     verifies exact 96-row SHA-256 digest, int4/text column metadata, NULL/empty/
     UTF-8 fidelity, and CommandComplete('SELECT 96').
  2. Explicit-transaction materialization-stage cancel: A runs BEGIN + uncommitted
     UPDATE on id=1, then large SELECT paused at 24 materialized rows. Real libpq
     PQgetCancel/PQcancel over an independent TCP socket wakes SQLKiller:
       - Cancelled SELECT returns SQLSTATE 57014, zero rows, PQTRANS_INERROR ('E')
       - Subsequent SELECT in aborted transaction returns 25P02, PQTRANS_INERROR
       - Observer B still reads committed S0 throughout
       - ROLLBACK returns PQTRANS_IDLE ('I'), A & B read exact S0, and B can lock
         & roll back id=1 (proving uncommitted write & locks released).
  3. Explicit-transaction materialization-stage EOF disconnect: A2 runs BEGIN +
     uncommitted UPDATE on id=1, then large SELECT paused at 24 materialized rows.
     Client shuts down the libpq TCP socket (SHUT_RDWR -> peer EOF) without
     Terminate or manual barrier release:
       - Server's connection-alive probe wakes SQLKiller mid-materialization
       - Client's blocked PQexec exits cleanly with transport failure (not TUPLES_OK)
       - Observer B confirms uncommitted write rolled back to S0 and row 1 lock
         released.

Usage:
    python3 -E pg_lifecycle_30.py <pg_port> <database> <table> <expected_digest_sha256>
"""
from __future__ import annotations

import ctypes as c
import ctypes.util
import hashlib
import json
import os
from pathlib import Path
import socket as pysocket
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
    LibpqClient,
    observe,
)

OID_INT4 = 23
OID_TEXT = 25
TOTAL_ROWS = 96
S0_SAMPLE_ROWS = [
    ["1", "10", "row_001"],
    ["2", "20", None],
    ["3", "30", ""],
    ["4", "40", "é_utf8"],
]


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


def resolve_libc() -> c.CDLL:
    libc_name = ctypes.util.find_library("c")
    if libc_name:
        return c.CDLL(libc_name)
    return c.CDLL(None)


def checkpoint(name: str, *args: Any) -> None:
    parts = ["PG_LIFECYCLE_30_CP", name] + [str(arg) for arg in args]
    print(" ".join(parts), flush=True)
    line = sys.stdin.readline()
    assert line.strip() == "continue", (
        f"unexpected checkpoint reply for {name}: {line!r}"
    )


def canonical_rows_digest_hex(rows: list[list[str | None]]) -> str:
    hasher = hashlib.sha256()
    hasher.update(len(rows).to_bytes(8, "big"))
    for row in rows:
        hasher.update(len(row).to_bytes(4, "big"))
        for cell in row:
            if cell is None:
                hasher.update(b"\x00")
            else:
                encoded = cell.encode("utf-8")
                hasher.update(b"\x01")
                hasher.update(len(encoded).to_bytes(4, "big"))
                hasher.update(encoded)
    return hasher.hexdigest()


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


def assert_sample_s0(obs: dict[str, Any], label: str) -> None:
    assert obs["status"] == PGRES_TUPLES_OK, (label, obs)
    assert obs["command"] == "SELECT 4", (label, obs)
    assert obs["rows_text"] == S0_SAMPLE_ROWS, (label, obs)
    fields = obs["fields"]
    assert [f["name"] for f in fields] == ["id", "v", "label"], (label, fields)
    assert fields[0]["oid"] == OID_INT4 and fields[0]["size"] == 4, (label, fields[0])
    assert fields[1]["oid"] == OID_INT4 and fields[1]["size"] == 4, (label, fields[1])
    assert fields[2]["oid"] == OID_TEXT and fields[2]["size"] == -1, (label, fields[2])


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
        f"protocol {protocol}: expected initial IDLE"
    )
    return conn


def run_protocol_suite(
    pq: LibpqClient,
    full_proto_fn: Any,
    pq_socket_fn: Any,
    libc_shutdown: Any,
    port: int,
    database: str,
    table: str,
    expected_digest: str,
    protocol: str,
) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    large_sql = f"SELECT id, v, label, payload FROM public.{table} ORDER BY id"
    sample_sql = (
        f"SELECT id, v, label FROM public.{table} WHERE id <= 4 ORDER BY id"
    )
    update_dirty_sql = f"UPDATE public.{table} SET v = 311 WHERE id = 1"
    update_eof_sql = f"UPDATE public.{table} SET v = 322 WHERE id = 1"
    update_lock_probe_sql = f"UPDATE public.{table} SET v = 333 WHERE id = 1"

    conn_a = None
    conn_b = None
    conn_eof = None
    try:
        conn_a = connect_libpq(pq, full_proto_fn, port, database, protocol)
        conn_b = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_a = pq.backend_pid(conn_a)
        pid_b = pq.backend_pid(conn_b)
        assert pid_a > 0 and pid_b > 0 and pid_a != pid_b

        # Baseline sample check on both A and B.
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_a, sample_sql)),
            f"{protocol}:baseline_a",
        )
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:baseline_b",
        )

        # ------------------------------------------------------------------
        # 1. Normal large-result control through materialization barrier.
        # ------------------------------------------------------------------
        checkpoint("arm_normal", protocol, pid_a, pid_b)
        norm_state: dict[str, Any] = {"obs": None, "error": None}

        def norm_worker() -> None:
            try:
                norm_state["obs"] = observe(pq, pq.exec_simple(conn_a, large_sql))
            except Exception as exc:  # pragma: no cover
                norm_state["error"] = repr(exc)

        norm_thread = threading.Thread(
            target=norm_worker,
            name=f"pg_lifecycle_30_norm_{protocol}",
            daemon=True,
        )
        try:
            norm_thread.start()
            checkpoint("wait_normal", protocol, pid_a, pid_b)
            assert_sample_s0(
                observe(pq, pq.exec_simple(conn_b, sample_sql)),
                f"{protocol}:b_during_normal_barrier",
            )
            checkpoint("release_normal", protocol, pid_a)
            norm_thread.join(timeout=20.0)
            assert not norm_thread.is_alive(), f"{protocol}: normal control hung"
            assert norm_state["error"] is None, (protocol, norm_state)
            obs_norm = norm_state["obs"]
            assert obs_norm is not None
            assert obs_norm["status"] == PGRES_TUPLES_OK, (protocol, obs_norm)
            assert obs_norm["command"] == f"SELECT {TOTAL_ROWS}", (protocol, obs_norm)
            assert len(obs_norm["rows_text"]) == TOTAL_ROWS
            fields = obs_norm["fields"]
            assert [f["name"] for f in fields] == ["id", "v", "label", "payload"]
            assert fields[0]["oid"] == OID_INT4 and fields[1]["oid"] == OID_INT4
            assert fields[2]["oid"] == OID_TEXT and fields[3]["oid"] == OID_TEXT
            actual_digest = canonical_rows_digest_hex(obs_norm["rows_text"])
            assert actual_digest == expected_digest, (
                f"{protocol}: digest mismatch: {actual_digest} != {expected_digest}"
            )
            assert pq.transaction_status(conn_a) == PQTRANS_IDLE
            records.append(
                {
                    "case_id": f"libpq_{protocol}_normal_mat_control",
                    "rows": TOTAL_ROWS,
                    "digest_sha256": actual_digest,
                }
            )
        finally:
            if norm_thread.is_alive():
                try:
                    checkpoint("release_normal", protocol, pid_a)
                except Exception:
                    pass
                norm_thread.join(timeout=5.0)

        # ------------------------------------------------------------------
        # 2. Explicit-tx dirty write + materialization-stage PQcancel.
        # ------------------------------------------------------------------
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")),
            "BEGIN",
            f"{protocol}:cancel_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, update_dirty_sql)),
            "UPDATE 1",
            f"{protocol}:cancel_dirty_update",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_before_cancel_barrier",
        )

        checkpoint("arm_cancel", protocol, pid_a, pid_b)
        cancel_obj = pq.PQgetCancel(conn_a)
        assert cancel_obj, f"{protocol}: PQgetCancel returned NULL"
        cancel_state: dict[str, Any] = {"obs": None, "error": None}

        def cancel_worker() -> None:
            try:
                cancel_state["obs"] = observe(pq, pq.exec_simple(conn_a, large_sql))
            except Exception as exc:  # pragma: no cover
                cancel_state["error"] = repr(exc)

        cancel_thread = threading.Thread(
            target=cancel_worker,
            name=f"pg_lifecycle_30_cancel_{protocol}",
            daemon=True,
        )
        try:
            cancel_thread.start()
            checkpoint("wait_cancel", protocol, pid_a, pid_b)
            assert_sample_s0(
                observe(pq, pq.exec_simple(conn_b, sample_sql)),
                f"{protocol}:b_during_cancel_barrier",
            )
            errbuf = c.create_string_buffer(256)
            cancel_ok = bool(pq.PQcancel(cancel_obj, errbuf, len(errbuf)))
            cancel_err = errbuf.value.decode("utf-8", errors="replace")
            assert cancel_ok, f"{protocol}: PQcancel failed: {cancel_err!r}"

            cancel_thread.join(timeout=15.0)
            assert not cancel_thread.is_alive(), f"{protocol}: cancel worker hung"
            assert cancel_state["error"] is None, (protocol, cancel_state)
            obs_cancel = cancel_state["obs"]
            assert obs_cancel is not None
            assert_fatal_error(obs_cancel, "57014", f"{protocol}:mat_cancel_57014")
            assert pq.transaction_status(conn_a) == PQTRANS_INERROR
        finally:
            if cancel_thread.is_alive():
                try:
                    cleanup_buf = c.create_string_buffer(256)
                    pq.PQcancel(cancel_obj, cleanup_buf, len(cleanup_buf))
                except Exception:
                    pass
                cancel_thread.join(timeout=5.0)
            pq.PQfreeCancel(cancel_obj)

        checkpoint("after_cancel", protocol, pid_a, pid_b)

        # Aborted tx rejects follow-up SELECT with 25P02, then ROLLBACK -> IDLE.
        assert_fatal_error(
            observe(pq, pq.exec_simple(conn_a, sample_sql)),
            "25P02",
            f"{protocol}:aborted_25p02",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:cancel_rollback",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE

        checkpoint("after_cancel_rollback", protocol, pid_a, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_a, sample_sql)),
            f"{protocol}:a_recovered_s0",
        )
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_recovered_s0",
        )

        # Verify row lock released: B can update & roll back id=1 immediately.
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "BEGIN")),
            "BEGIN",
            f"{protocol}:b_lock_probe_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, update_lock_probe_sql)),
            "UPDATE 1",
            f"{protocol}:b_lock_probe_upd",
            expected_tuples="1",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:b_lock_probe_rollback",
        )
        records.append(
            {
                "case_id": f"libpq_{protocol}_tx_mat_cancel_57014_rollback",
                "sqlstate": "57014",
                "aborted_followup_sqlstate": "25P02",
            }
        )

        # ------------------------------------------------------------------
        # 3. Explicit-tx dirty write + materialization-stage peer EOF.
        # ------------------------------------------------------------------
        conn_eof = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_eof = pq.backend_pid(conn_eof)
        assert pid_eof > 0 and pid_eof not in (pid_a, pid_b)
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_eof, "BEGIN")),
            "BEGIN",
            f"{protocol}:eof_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_eof, update_eof_sql)),
            "UPDATE 1",
            f"{protocol}:eof_dirty_update",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_eof) == PQTRANS_INTRANS

        checkpoint("arm_eof", protocol, pid_eof, pid_b)
        eof_state: dict[str, Any] = {"obs": None, "error": None}

        def eof_worker() -> None:
            try:
                res = pq.exec_simple(conn_eof, large_sql)
                if not res:
                    eof_state["obs"] = {
                        "status": None,
                        "conn_status": pq.status(conn_eof),
                        "error": pq.error_message(conn_eof),
                    }
                else:
                    eof_state["obs"] = observe(pq, res)
            except Exception as exc:  # pragma: no cover
                eof_state["error"] = repr(exc)

        eof_thread = threading.Thread(
            target=eof_worker,
            name=f"pg_lifecycle_30_eof_{protocol}",
            daemon=True,
        )
        try:
            eof_thread.start()
            checkpoint("wait_eof", protocol, pid_eof, pid_b)
            assert_sample_s0(
                observe(pq, pq.exec_simple(conn_b, sample_sql)),
                f"{protocol}:b_during_eof_barrier",
            )
            fd = int(pq_socket_fn(conn_eof))
            assert fd >= 0, f"{protocol}: invalid PQsocket fd={fd}"
            rc = int(libc_shutdown(fd, pysocket.SHUT_RDWR))
            assert rc == 0, f"{protocol}: shutdown(SHUT_RDWR) failed rc={rc}"

            eof_thread.join(timeout=15.0)
            assert not eof_thread.is_alive(), f"{protocol}: eof worker hung"
            assert eof_state["error"] is None, (protocol, eof_state)
            obs_eof = eof_state["obs"]
            assert obs_eof is not None
            assert obs_eof["status"] != PGRES_TUPLES_OK, (
                f"{protocol}: EOF query must not report TUPLES_OK: {obs_eof}"
            )
        finally:
            if eof_thread.is_alive():
                try:
                    fd = int(pq_socket_fn(conn_eof))
                    if fd >= 0:
                        libc_shutdown(fd, pysocket.SHUT_RDWR)
                except Exception:
                    pass
                eof_thread.join(timeout=5.0)
            if conn_eof is not None:
                pq.finish(conn_eof)
                conn_eof = None

        checkpoint("after_eof", protocol, pid_eof, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_after_eof_s0",
        )
        # Verify dead conn_eof released row lock on id=1.
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "BEGIN")),
            "BEGIN",
            f"{protocol}:b_eof_lock_probe_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, update_lock_probe_sql)),
            "UPDATE 1",
            f"{protocol}:b_eof_lock_probe_upd",
            expected_tuples="1",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:b_eof_lock_probe_rollback",
        )
        records.append(
            {
                "case_id": f"libpq_{protocol}_tx_mat_eof_disconnect_rollback",
                "disconnect_mode": "SHUT_RDWR",
            }
        )
    finally:
        if conn_eof is not None:
            pq.finish(conn_eof)
        if conn_a is not None:
            if pq.transaction_status(conn_a) in (PQTRANS_INTRANS, PQTRANS_INERROR):
                try:
                    res = pq.exec_simple(conn_a, "ROLLBACK")
                    if res:
                        pq.PQclear(res)
                except Exception:
                    pass
            pq.finish(conn_a)
        if conn_b is not None:
            if pq.transaction_status(conn_b) in (PQTRANS_INTRANS, PQTRANS_INERROR):
                try:
                    res = pq.exec_simple(conn_b, "ROLLBACK")
                    if res:
                        pq.PQclear(res)
                except Exception:
                    pass
            pq.finish(conn_b)

    checkpoint("after_proto_close", protocol)
    return records


def main() -> int:
    if len(sys.argv) != 5:
        raise SystemExit(
            "usage: pg_lifecycle_30.py <pg_port> <database> <table> <expected_digest_sha256>"
        )
    port = int(sys.argv[1])
    database = sys.argv[2]
    table = sys.argv[3]
    expected_digest = sys.argv[4]

    pq = LibpqClient(resolve_libpq_library())
    libpq_version = pq.lib_version()
    assert libpq_version >= 180000, f"libpq 18+ required, got {libpq_version}"

    full_proto_fn = getattr(pq._lib, "PQfullProtocolVersion")
    full_proto_fn.restype = c.c_int
    full_proto_fn.argtypes = [c.c_void_p]

    pq_socket_fn = getattr(pq._lib, "PQsocket")
    pq_socket_fn.restype = c.c_int
    pq_socket_fn.argtypes = [c.c_void_p]

    libc = resolve_libc()
    libc_shutdown = getattr(libc, "shutdown")
    libc_shutdown.restype = c.c_int
    libc_shutdown.argtypes = [c.c_int, c.c_int]

    all_records: list[dict[str, Any]] = []
    for protocol in ("3.0", "3.2"):
        all_records.extend(
            run_protocol_suite(
                pq,
                full_proto_fn,
                pq_socket_fn,
                libc_shutdown,
                port,
                database,
                table,
                expected_digest,
                protocol,
            )
        )

    unique_ids = sorted({rec["case_id"] for rec in all_records})
    summary = {
        "libpq_version": libpq_version,
        "cases": len(all_records),
        "unique_cases": len(unique_ids),
        "records": all_records,
    }
    print(f"PG_LIFECYCLE_30_SUMMARY {json.dumps(summary)}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
