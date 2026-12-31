# Copyright 2026 AsterSQL.
"""Task 27 (pg_lifecycle_27): Real libpq 18 slow-read & pause-resume probe.

Exercises a real external libpq 18 client across PostgreSQL protocols 3.0 and 3.2
against a deterministic 96-row (~1.5 MiB) dataset with small client SO_RCVBUF:
  1. Normal read (`PQsendQuery` + `PQsetSingleRowMode` + full-speed `PQgetResult`).
  2. Fixed positive-rate slow read (`slow_rate_bps` bytes/sec paced consumption),
     recording cumulative bytes read vs wall-clock elapsed time.
  3. Pause-after-complete-rows & resume (`checkpoint("paused_after_rows", ...)`),
     halting all socket reads while the server proves genuine OS-level kernel
     send blocking (`active_writing_frames >= 1`, `current_write_stall_nanos`,
     `active_pending_send_bytes > 0`) and same-Server MySQL performs real reads,
     then resuming and verifying byte-for-byte / value-for-value completeness.

Usage:
    python3 -E pg_lifecycle_27.py <pg_port> <database> <slow_table> <slow_rate_bps>
"""
from __future__ import annotations

import ctypes as c
import ctypes.util
import hashlib
import json
import os
from pathlib import Path
import resource
import socket
import struct
import sys
import time
import tracemalloc
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg16_libpq_common import (  # noqa: E402
    CONNECTION_OK,
    PGRES_TUPLES_OK,
    PQTRANS_IDLE,
    LibpqClient,
)

PGRES_SINGLE_TUPLE = 9
TOTAL_SLOW_ROWS = 96
PAUSE_AFTER_ROWS = 5
CLIENT_SO_RCVBUF_BYTES = 8192
OID_INT4 = 23
OID_INT8 = 20
OID_TEXT = 25
OID_VARCHAR = 1043
EXPECTED_COL_NAMES = ["id", "n", "big", "body", "tag"]
EXPECTED_COL_OIDS = [OID_INT4, OID_INT4, OID_INT8, OID_TEXT, OID_VARCHAR]
EXPECTED_COL_SIZES = [4, 4, 8, -1, -1]
EXPECTED_COL_MODS = [-1, -1, -1, -1, 68]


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
    parts = ["PG_LIFECYCLE_27_CP", name] + [str(arg) for arg in args]
    print(" ".join(parts), flush=True)
    line = sys.stdin.readline()
    assert line.strip() == "continue", (
        f"unexpected checkpoint reply for {name}: {line!r}"
    )


def ru_maxrss_bytes() -> int:
    raw = int(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)
    return raw if sys.platform == "darwin" else raw * 1024


def configure_and_read_socket_buffers(fd: int, rcvbuf_bytes: int) -> dict[str, int | None]:
    if fd < 0:
        return {"so_rcvbuf": None, "so_sndbuf": None}
    dup = socket.fromfd(fd, socket.AF_INET, socket.SOCK_STREAM)
    try:
        dup.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf_bytes)
        return {
            "so_rcvbuf": int(dup.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF)),
            "so_sndbuf": int(dup.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF)),
        }
    finally:
        dup.close()


def expected_slow_row(row_id: int) -> list[bytes | None]:
    if row_id == 1:
        return [
            b"1",
            b"0",
            b"0",
            "行1: café\t'quoted'\\line2\n😀".encode("utf-8"),
            b"r001",
        ]
    if row_id == 2:
        return [b"2", None, None, None, None]
    if row_id == 3:
        return [b"3", b"-1", b"-1", b"", b""]
    if row_id == 4:
        return [
            b"4",
            b"-2147483648",
            b"-9223372036854775808",
            ("S004-MIN-" + "0123456789abcdef" * 1024).encode("ascii"),
            b"edge-min",
        ]
    if row_id == 5:
        return [
            b"5",
            b"2147483647",
            b"9223372036854775807",
            ("S005-MAX-" + "fedcba9876543210" * 1024).encode("ascii"),
            b"edge-max",
        ]

    if row_id % 8 == 0:
        n_val: bytes | None = None
        big_val: bytes | None = None
    else:
        n_val = str(row_id * 17 - 500).encode("ascii")
        big_val = str(row_id * 1_000_000_007 - 3_000_000_000).encode("ascii")

    if row_id % 9 == 0:
        body_val = (f"S{row_id:03d}-U-" + "中Aé9" * 2048 + f"-END{row_id:03d}").encode("utf-8")
    else:
        body_val = (
            f"S{row_id:03d}-A-" + "abcdefgh01234567" * 1024 + f"-END{row_id:03d}"
        ).encode("ascii")

    m6 = row_id % 6
    if m6 == 0:
        tag_val: bytes | None = None
    elif m6 == 1:
        tag_val = b""
    else:
        tag_val = f"slow-{row_id:03d}-é".encode("utf-8")

    return [str(row_id).encode("ascii"), n_val, big_val, body_val, tag_val]


def canonical_rows_digest(rows: list[list[bytes | None]]) -> str:
    h = hashlib.sha256()
    h.update(struct.pack("!Q", len(rows)))
    for row in rows:
        h.update(struct.pack("!I", len(row)))
        for cell in row:
            if cell is None:
                h.update(b"\x00")
            else:
                h.update(b"\x01")
                h.update(struct.pack("!I", len(cell)))
                h.update(cell)
    return h.hexdigest()


def assert_result_metadata(pq: LibpqClient, res: Any, label: str) -> None:
    nfields = int(pq.PQnfields(res))
    assert nfields == 5, (label, nfields)
    for col in range(5):
        name = pq.PQfname(res, col).decode("utf-8")
        oid = int(pq.PQftype(res, col))
        size = int(pq.PQfsize(res, col))
        mod = int(pq.PQfmod(res, col))
        fmt = int(pq.PQfformat(res, col))
        assert name == EXPECTED_COL_NAMES[col], (label, col, name)
        assert oid == EXPECTED_COL_OIDS[col], (label, col, oid)
        assert size == EXPECTED_COL_SIZES[col], (label, col, size)
        assert mod == EXPECTED_COL_MODS[col], (label, col, mod)
        assert fmt == 0, (label, col, fmt)


def extract_single_row(pq: LibpqClient, res: Any) -> tuple[list[bytes | None], int]:
    assert int(pq.PQntuples(res)) == 1
    row: list[bytes | None] = []
    payload_bytes = 0
    for col in range(5):
        if int(pq.PQgetisnull(res, 0, col)) != 0:
            row.append(None)
            continue
        length = int(pq.PQgetlength(res, 0, col))
        ptr = pq.PQgetvalue(res, 0, col)
        raw = c.string_at(ptr, length) if length > 0 else b""
        payload_bytes += len(raw)
        row.append(raw)
    return row, payload_bytes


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
        "10",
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
        f"protocol {protocol}: expected PQfullProtocolVersion={expected_full}, got {actual_full}"
    )
    assert pq.transaction_status(conn) == PQTRANS_IDLE
    return conn


def run_single_row_case(
    pq: LibpqClient,
    result_mem_fn: Any,
    single_row_fn: Any,
    conn: Any,
    sql: str,
    expected_rows: list[list[bytes | None]],
    expected_digest: str,
    label: str,
    mode: str,
    protocol: str,
    pid: int,
    sock_bufs: dict[str, int | None],
    slow_rate_bps: int | None = None,
    pause_after_rows: int | None = None,
) -> dict[str, Any]:
    checkpoint("before_case", label)
    tracemalloc.reset_peak()
    t0 = time.perf_counter_ns()
    sent = int(pq.PQsendQuery(conn, sql.encode("utf-8")))
    assert sent == 1, f"{label}: PQsendQuery failed: {pq.error_message(conn)}"
    srm = int(single_row_fn(conn))
    assert srm == 1, f"{label}: PQsetSingleRowMode failed"

    collected: list[list[bytes | None]] = []
    payload_bytes = 0
    first_row_ns: int | None = None
    max_single_row_pgresult_mem = 0
    saw_final_tuples_ok = False
    paused_at_bytes: int | None = None
    paused_at_ns: int | None = None
    pause_duration_ns: int | None = None
    progress_samples: list[dict[str, int]] = []

    while True:
        res = pq.PQgetResult(conn)
        if not res:
            break
        try:
            status = int(pq.PQresultStatus(res))
            mem = int(result_mem_fn(res))
            if status == PGRES_SINGLE_TUPLE:
                now_ns = time.perf_counter_ns()
                if first_row_ns is None:
                    first_row_ns = max(1, now_ns - t0)
                max_single_row_pgresult_mem = max(max_single_row_pgresult_mem, mem)
                if len(collected) == 0:
                    assert_result_metadata(pq, res, label)
                row, row_bytes = extract_single_row(pq, res)
                row_idx = len(collected)
                assert row == expected_rows[row_idx], (
                    f"{label}: row {row_idx + 1} mismatch"
                )
                collected.append(row)
                payload_bytes += row_bytes

                if len(collected) % 16 == 0 or len(collected) == len(expected_rows):
                    progress_samples.append(
                        {
                            "rows_read": len(collected),
                            "payload_bytes": payload_bytes,
                            "elapsed_ms": int((time.perf_counter_ns() - t0) // 1_000_000),
                        }
                    )

                if pause_after_rows is not None and len(collected) == pause_after_rows:
                    pause_start_ns = time.perf_counter_ns()
                    paused_at_bytes = payload_bytes
                    paused_at_ns = max(1, pause_start_ns - t0)
                    checkpoint(
                        "paused_after_rows",
                        label,
                        len(collected),
                        payload_bytes,
                        int(paused_at_ns // 1_000_000),
                    )
                    pause_duration_ns = max(1, time.perf_counter_ns() - pause_start_ns)

                if slow_rate_bps is not None and slow_rate_bps > 0:
                    target_elapsed_sec = payload_bytes / float(slow_rate_bps)
                    actual_elapsed_sec = (time.perf_counter_ns() - t0) / 1e9
                    remaining_sec = target_elapsed_sec - actual_elapsed_sec
                    if remaining_sec > 0.001:
                        time.sleep(remaining_sec)
            elif status == PGRES_TUPLES_OK:
                saw_final_tuples_ok = True
                assert int(pq.PQntuples(res)) == 0, label
                assert pq.PQcmdStatus(res).decode("utf-8") == f"SELECT {len(expected_rows)}"
            else:
                raise AssertionError(
                    f"{label}: unexpected status {status}: {pq.error_message(conn)}"
                )
        finally:
            pq.PQclear(res)

    t_done = time.perf_counter_ns()
    _, py_peak = tracemalloc.get_traced_memory()
    assert saw_final_tuples_ok, f"{label}: missing final PGRES_TUPLES_OK"
    assert first_row_ns is not None and first_row_ns > 0
    assert len(collected) == len(expected_rows), (label, len(collected))
    assert collected == expected_rows, f"{label}: full row content mismatch"
    actual_digest = canonical_rows_digest(collected)
    assert actual_digest == expected_digest, f"{label}: digest mismatch"
    assert pq.transaction_status(conn) == PQTRANS_IDLE

    total_ns = max(1, t_done - t0)
    effective_bps = int(payload_bytes * 1_000_000_000 // total_ns)
    if slow_rate_bps is not None:
        # Must reflect genuine slow-rate pacing (within reasonable upper margin).
        assert effective_bps <= int(slow_rate_bps * 1.45), (
            f"{label}: slow read was not paced: effective={effective_bps} B/s, target={slow_rate_bps} B/s"
        )
    if pause_after_rows is not None:
        assert paused_at_bytes is not None and paused_at_bytes > 0
        assert pause_duration_ns is not None and pause_duration_ns >= 100_000_000

    record = {
        "case_id": label,
        "protocol": protocol,
        "pid": pid,
        "mode": mode,
        "rows": len(collected),
        "payload_bytes": payload_bytes,
        "digest_sha256": actual_digest,
        "first_row_latency_ns": first_row_ns,
        "total_latency_ns": total_ns,
        "effective_bytes_per_sec": effective_bps,
        "target_rate_bytes_per_sec": slow_rate_bps,
        "paused_after_rows": pause_after_rows,
        "paused_at_payload_bytes": paused_at_bytes,
        "paused_at_elapsed_ns": paused_at_ns,
        "pause_duration_ns": pause_duration_ns,
        "progress_samples": progress_samples,
        "max_single_row_pgresult_mem_bytes": max_single_row_pgresult_mem,
        "client_py_tracemalloc_peak_bytes": py_peak,
        "client_ru_maxrss_bytes": ru_maxrss_bytes(),
        "socket_buffers": sock_bufs,
    }
    checkpoint("after_case", label)
    return record


def main() -> None:
    if len(sys.argv) != 5:
        raise SystemExit(
            "usage: pg_lifecycle_27.py <pg_port> <database> <slow_table> <slow_rate_bps>"
        )
    port = int(sys.argv[1])
    database = sys.argv[2]
    slow_table = sys.argv[3]
    slow_rate_bps = int(sys.argv[4])
    assert slow_rate_bps > 0, f"slow_rate_bps must be positive: {slow_rate_bps}"

    lib_path = resolve_libpq_library()
    for key in list(os.environ):
        if key.startswith("PG") and key != "PG_LIBPQ_LIBRARY":
            del os.environ[key]

    expected_rows = [expected_slow_row(i) for i in range(1, TOTAL_SLOW_ROWS + 1)]
    expected_digest = canonical_rows_digest(expected_rows)
    sql = (
        f"SELECT id, n, big, body, tag FROM public.{slow_table} "
        f"ORDER BY id"
    )

    tracemalloc.start()
    try:
        pq = LibpqClient(library_path=lib_path)
        lib_ver = pq.lib_version()
        assert lib_ver >= 180000, f"libpq 18+ is required, got {lib_ver}"

        full_proto_fn = getattr(pq._lib, "PQfullProtocolVersion")
        full_proto_fn.restype = c.c_int
        full_proto_fn.argtypes = [c.c_void_p]

        result_mem_fn = getattr(pq._lib, "PQresultMemorySize")
        result_mem_fn.restype = c.c_size_t
        result_mem_fn.argtypes = [c.c_void_p]

        socket_fn = getattr(pq._lib, "PQsocket")
        socket_fn.restype = c.c_int
        socket_fn.argtypes = [c.c_void_p]

        single_row_fn = getattr(pq._lib, "PQsetSingleRowMode")
        single_row_fn.restype = c.c_int
        single_row_fn.argtypes = [c.c_void_p]

        measurements: list[dict[str, Any]] = []
        for protocol in ("3.0", "3.2"):
            conn = None
            try:
                conn = connect_libpq(pq, full_proto_fn, port, database, protocol)
                pid = pq.backend_pid(conn)
                sock_bufs = configure_and_read_socket_buffers(
                    int(socket_fn(conn)), CLIENT_SO_RCVBUF_BYTES
                )
                measurements.append(
                    run_single_row_case(
                        pq,
                        result_mem_fn,
                        single_row_fn,
                        conn,
                        sql,
                        expected_rows,
                        expected_digest,
                        f"libpq_{protocol}_normal_read",
                        "normal_single_row",
                        protocol,
                        pid,
                        sock_bufs,
                    )
                )
                measurements.append(
                    run_single_row_case(
                        pq,
                        result_mem_fn,
                        single_row_fn,
                        conn,
                        sql,
                        expected_rows,
                        expected_digest,
                        f"libpq_{protocol}_slow_read_paced",
                        "fixed_rate_slow_read",
                        protocol,
                        pid,
                        sock_bufs,
                        slow_rate_bps=slow_rate_bps,
                    )
                )
                measurements.append(
                    run_single_row_case(
                        pq,
                        result_mem_fn,
                        single_row_fn,
                        conn,
                        sql,
                        expected_rows,
                        expected_digest,
                        f"libpq_{protocol}_pause_resume_blocked",
                        "pause_resume_real_blocked_send",
                        protocol,
                        pid,
                        sock_bufs,
                        pause_after_rows=PAUSE_AFTER_ROWS,
                    )
                )
            finally:
                if conn is not None:
                    pq.finish(conn)
            checkpoint("after_proto_close", protocol)

        summary = {
            "libpq_version": lib_ver,
            "cases": len(measurements),
            "unique_cases": len({m["case_id"] for m in measurements}),
            "client_final_ru_maxrss_bytes": ru_maxrss_bytes(),
            "measurements": measurements,
        }
        print(
            f"PG_LIFECYCLE_27_SUMMARY {json.dumps(summary, sort_keys=True)}",
            flush=True,
        )
    finally:
        tracemalloc.stop()


if __name__ == "__main__":
    main()
