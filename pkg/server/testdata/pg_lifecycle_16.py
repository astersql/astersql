# Copyright 2026 AsterSQL.
"""Task 16 (pg_lifecycle_16): Real libpq 18 materialization & first-row latency probe.

Measures client-side latency, throughput, libpq PGresult memory (`PQresultMemorySize`),
single-row mode (`PQsetSingleRowMode`) vs default full-result buffering, Python
allocation peak (`tracemalloc`), client process RSS (`ru_maxrss`), and OS socket
buffers (`SO_RCVBUF`/`SO_SNDBUF`) across PostgreSQL protocols 3.0 and 3.2:
  1. Simple Query (`PQexec`) ladder: 0, 64, 512 rows (text format, default buffer).
  2. Wide single-row (64 KiB) and 32 wide rows via `PQexecParams` (text & binary).
  3. Extended prepared (`PQprepare` + `PQexecPrepared`) text vs binary on 512 rows.
  4. Single-row streaming consumption (`PQsendQuery` + `PQsetSingleRowMode` +
     `PQgetResult` loop) on 512 rows: records time to first `PGRES_SINGLE_TUPLE`
     and compares per-row `PQresultMemorySize` against default full-result
     `PQresultMemorySize` (client buffer accounted separately from server memory).

Usage:
    python3 -E pg_lifecycle_16.py <pg_port> <database> <ladder_table> <wide_table>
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
    PGRES_COMMAND_OK,
    PGRES_TUPLES_OK,
    PQTRANS_IDLE,
    LibpqClient,
)

PGRES_SINGLE_TUPLE = 9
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
    parts = ["PG_LIFECYCLE_16_CP", name] + [str(arg) for arg in args]
    print(" ".join(parts), flush=True)
    line = sys.stdin.readline()
    assert line.strip() == "continue", (
        f"unexpected checkpoint reply for {name}: {line!r}"
    )


def ru_maxrss_bytes() -> int:
    raw = int(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)
    # macOS reports bytes; Linux reports KiB.
    return raw if sys.platform == "darwin" else raw * 1024


def read_socket_buffers(fd: int) -> dict[str, int | None]:
    if fd < 0:
        return {"so_rcvbuf": None, "so_sndbuf": None}
    dup = socket.fromfd(fd, socket.AF_INET, socket.SOCK_STREAM)
    try:
        return {
            "so_rcvbuf": int(dup.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF)),
            "so_sndbuf": int(dup.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF)),
        }
    finally:
        dup.close()


def expected_ladder_row(row_id: int) -> list[bytes | None]:
    m6 = row_id % 6
    if m6 == 0:
        n_val: bytes | None = None
        big_val: bytes | None = None
    elif m6 == 1:
        n_val = b"0"
        big_val = b"0"
    elif m6 == 2:
        n_val = b"-1"
        big_val = b"-1"
    elif m6 == 3:
        n_val = b"-2147483648"
        big_val = b"-9223372036854775808"
    elif m6 == 4:
        n_val = b"2147483647"
        big_val = b"9223372036854775807"
    else:
        n_val = str(row_id * 10 - 1000).encode("ascii")
        big_val = str(row_id * 1_000_000_007 - 5_000_000_000).encode("ascii")

    m7 = row_id % 7
    if m7 == 0:
        body_val: bytes | None = None
    elif m7 == 1:
        body_val = b""
    elif m7 == 2:
        body_val = f"行{row_id}: café\t'quoted'\\line2\n😀".encode("utf-8")
    elif m7 == 3:
        body_val = (f"row-{row_id:04d}-s-" + "abc123_" * 20).encode("utf-8")
    elif m7 == 4:
        body_val = (f"row-{row_id:04d}-m-" + "0123456789abcdef" * 40).encode("utf-8")
    elif m7 == 5:
        body_val = (f"row-{row_id:04d}-w-" + "中Aé9" * 160).encode("utf-8")
    else:
        body_val = (f"row-{row_id:04d}-l-" + "payload_block_XY" * 120).encode("utf-8")

    m5 = row_id % 5
    if m5 == 0:
        tag_val: bytes | None = None
    elif m5 == 1:
        tag_val = b""
    elif m5 == 2:
        tag_val = f"t{row_id:03d}".encode("utf-8")
    elif m5 == 3:
        tag_val = f"标签-{row_id:03d}-é".encode("utf-8")
    else:
        tag_val = (f"tag_{row_id:03d}_" + "x" * 32).encode("utf-8")

    return [str(row_id).encode("ascii"), n_val, big_val, body_val, tag_val]


def expected_wide_row(row_id: int) -> list[bytes | None]:
    if row_id == 1:
        return [
            b"1",
            b"1001",
            b"10000000001",
            ("W1-" + "0123456789abcdef" * 4096).encode("ascii"),
            b"wide-64k",
        ]
    if row_id == 2:
        return [b"2", None, None, None, None]
    if row_id == 3:
        return [b"3", b"0", b"0", b"", b""]
    return [
        str(row_id).encode("ascii"),
        str(row_id).encode("ascii"),
        str(row_id * 100000).encode("ascii"),
        (f"W{row_id:02d}-" + "abcdefghij012345" * 512).encode("ascii"),
        f"wide-{row_id:02d}".encode("ascii"),
    ]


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


def assert_result_metadata(
    pq: LibpqClient, res: Any, expected_format: int, label: str
) -> None:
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
        assert fmt == expected_format, (label, col, fmt, expected_format)


def extract_canonical_rows(
    pq: LibpqClient, res: Any, expected_format: int
) -> tuple[list[list[bytes | None]], int]:
    ntuples = int(pq.PQntuples(res))
    rows: list[list[bytes | None]] = []
    payload_bytes = 0
    for r in range(ntuples):
        row: list[bytes | None] = []
        for col in range(5):
            if int(pq.PQgetisnull(res, r, col)) != 0:
                row.append(None)
                continue
            length = int(pq.PQgetlength(res, r, col))
            ptr = pq.PQgetvalue(res, r, col)
            raw = c.string_at(ptr, length) if length > 0 else b""
            payload_bytes += len(raw)
            if expected_format == 1:
                if col in (0, 1):
                    assert len(raw) == 4, (r, col, len(raw))
                    val = struct.unpack("!i", raw)[0]
                    row.append(str(val).encode("ascii"))
                elif col == 2:
                    assert len(raw) == 8, (r, col, len(raw))
                    val = struct.unpack("!q", raw)[0]
                    row.append(str(val).encode("ascii"))
                else:
                    row.append(raw)
            else:
                row.append(raw)
        rows.append(row)
    return rows, payload_bytes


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


def run_protocol_measurements(
    pq: LibpqClient,
    full_proto_fn: Any,
    result_mem_fn: Any,
    socket_fn: Any,
    single_row_fn: Any,
    port: int,
    database: str,
    ladder_table: str,
    wide_table: str,
    protocol: str,
    measurements: list[dict[str, Any]],
) -> None:
    conn = None
    try:
        conn = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid = pq.backend_pid(conn)
        sock_bufs = read_socket_buffers(int(socket_fn(conn)))

        # 1. Simple Query (PQexec) ladder: 0, 64, 512 rows (default buffered mode)
        full_512_pgresult_mem = 0
        for row_limit in (0, 64, 512):
            label = f"libpq_{protocol}_simple_ladder_{row_limit}"
            checkpoint("before_case", label)
            sql = (
                f"SELECT id, n, big, body, tag FROM public.{ladder_table} "
                f"WHERE id <= {row_limit} ORDER BY id"
            )
            expected = [expected_ladder_row(i) for i in range(1, row_limit + 1)]
            expected_digest = canonical_rows_digest(expected)

            tracemalloc.reset_peak()
            t0 = time.perf_counter_ns()
            res = pq.PQexec(conn, sql.encode("utf-8"))
            t_done = time.perf_counter_ns()
            try:
                assert res, f"{label}: NULL PGresult"
                assert int(pq.PQresultStatus(res)) == PGRES_TUPLES_OK, (
                    label,
                    int(pq.PQresultStatus(res)),
                    pq.error_message(conn),
                )
                assert pq.PQcmdStatus(res).decode("utf-8") == f"SELECT {row_limit}"
                assert_result_metadata(pq, res, 0, label)
                pg_res_mem = int(result_mem_fn(res))
                rows, payload_bytes = extract_canonical_rows(pq, res, 0)
                assert rows == expected, f"{label}: row content mismatch"
                actual_digest = canonical_rows_digest(rows)
                assert actual_digest == expected_digest, f"{label}: digest mismatch"
            finally:
                if res:
                    pq.PQclear(res)
            _, py_peak = tracemalloc.get_traced_memory()
            assert pq.transaction_status(conn) == PQTRANS_IDLE
            if row_limit == 512:
                full_512_pgresult_mem = pg_res_mem
                assert pg_res_mem >= payload_bytes, (label, pg_res_mem, payload_bytes)
            total_ns = max(1, t_done - t0)
            measurements.append(
                {
                    "case_id": label,
                    "protocol": protocol,
                    "pid": pid,
                    "mode": "simple_default_buffered",
                    "format": "text",
                    "rows": row_limit,
                    "payload_bytes": payload_bytes,
                    "digest_sha256": actual_digest,
                    "first_row_latency_ns": None if row_limit == 0 else total_ns,
                    "total_latency_ns": total_ns,
                    "client_pgresult_mem_bytes": pg_res_mem,
                    "client_py_tracemalloc_peak_bytes": py_peak,
                    "client_ru_maxrss_bytes": ru_maxrss_bytes(),
                    "socket_buffers": sock_bufs,
                }
            )
            checkpoint("after_case", label)

        # 2. Single-row mode (PQsendQuery + PQsetSingleRowMode) on 512 rows:
        #    explicitly separates client single-row buffer from server materialization.
        label = f"libpq_{protocol}_single_row_mode_512"
        checkpoint("before_case", label)
        sql = (
            f"SELECT id, n, big, body, tag FROM public.{ladder_table} "
            f"WHERE id <= 512 ORDER BY id"
        )
        expected = [expected_ladder_row(i) for i in range(1, 513)]
        expected_digest = canonical_rows_digest(expected)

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
        while True:
            res = pq.PQgetResult(conn)
            if not res:
                break
            try:
                status = int(pq.PQresultStatus(res))
                mem = int(result_mem_fn(res))
                if status == PGRES_SINGLE_TUPLE:
                    if first_row_ns is None:
                        first_row_ns = time.perf_counter_ns() - t0
                    max_single_row_pgresult_mem = max(
                        max_single_row_pgresult_mem, mem
                    )
                    assert_result_metadata(pq, res, 0, label)
                    chunk_rows, chunk_bytes = extract_canonical_rows(pq, res, 0)
                    assert len(chunk_rows) == 1, (label, len(chunk_rows))
                    collected.extend(chunk_rows)
                    payload_bytes += chunk_bytes
                elif status == PGRES_TUPLES_OK:
                    saw_final_tuples_ok = True
                    assert int(pq.PQntuples(res)) == 0, label
                    assert pq.PQcmdStatus(res).decode("utf-8") == "SELECT 512"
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
        assert collected == expected, f"{label}: single-row content mismatch"
        actual_digest = canonical_rows_digest(collected)
        assert actual_digest == expected_digest
        assert pq.transaction_status(conn) == PQTRANS_IDLE
        # Client single-row PGresult memory must be dramatically smaller than
        # full-buffered PGresult memory (proving client buffer is measured independently).
        assert (
            max_single_row_pgresult_mem > 0
            and max_single_row_pgresult_mem < full_512_pgresult_mem
        ), (label, max_single_row_pgresult_mem, full_512_pgresult_mem)
        measurements.append(
            {
                "case_id": label,
                "protocol": protocol,
                "pid": pid,
                "mode": "single_row_mode",
                "format": "text",
                "rows": 512,
                "payload_bytes": payload_bytes,
                "digest_sha256": actual_digest,
                "first_row_latency_ns": first_row_ns,
                "total_latency_ns": max(1, t_done - t0),
                "client_pgresult_mem_bytes": max_single_row_pgresult_mem,
                "client_full_buffered_pgresult_mem_bytes": full_512_pgresult_mem,
                "client_py_tracemalloc_peak_bytes": py_peak,
                "client_ru_maxrss_bytes": ru_maxrss_bytes(),
                "socket_buffers": sock_bufs,
            }
        )
        checkpoint("after_case", label)

        # 3. Wide single-row (64 KiB) & 32 wide rows via PQexecParams (text & binary)
        for wide_label, where_clause, expected_ids in [
            ("wide_single_64k", "WHERE id = 1", [1]),
            ("wide_all_32", "", list(range(1, 33))),
        ]:
            expected = [expected_wide_row(i) for i in expected_ids]
            expected_digest = canonical_rows_digest(expected)
            sql = (
                f"SELECT id, n, big, body, tag FROM public.{wide_table} "
                f"{where_clause} ORDER BY id"
            )
            for fmt_name, fmt_code in (("text", 0), ("binary", 1)):
                label = f"libpq_{protocol}_{wide_label}_{fmt_name}"
                checkpoint("before_case", label)
                tracemalloc.reset_peak()
                t0 = time.perf_counter_ns()
                res = pq.PQexecParams(
                    conn, sql.encode("utf-8"), 0, None, None, None, None, fmt_code
                )
                t_done = time.perf_counter_ns()
                try:
                    assert res, f"{label}: NULL PGresult"
                    assert int(pq.PQresultStatus(res)) == PGRES_TUPLES_OK, (
                        label,
                        int(pq.PQresultStatus(res)),
                        pq.error_message(conn),
                    )
                    assert (
                        pq.PQcmdStatus(res).decode("utf-8")
                        == f"SELECT {len(expected_ids)}"
                    )
                    assert_result_metadata(pq, res, fmt_code, label)
                    pg_res_mem = int(result_mem_fn(res))
                    rows, payload_bytes = extract_canonical_rows(pq, res, fmt_code)
                    assert rows == expected, f"{label}: wide content mismatch"
                    actual_digest = canonical_rows_digest(rows)
                    assert actual_digest == expected_digest
                finally:
                    if res:
                        pq.PQclear(res)
                _, py_peak = tracemalloc.get_traced_memory()
                assert pq.transaction_status(conn) == PQTRANS_IDLE
                measurements.append(
                    {
                        "case_id": label,
                        "protocol": protocol,
                        "pid": pid,
                        "mode": "extended_exec_params",
                        "format": fmt_name,
                        "rows": len(expected_ids),
                        "payload_bytes": payload_bytes,
                        "digest_sha256": actual_digest,
                        "first_row_latency_ns": max(1, t_done - t0),
                        "total_latency_ns": max(1, t_done - t0),
                        "client_pgresult_mem_bytes": pg_res_mem,
                        "client_py_tracemalloc_peak_bytes": py_peak,
                        "client_ru_maxrss_bytes": ru_maxrss_bytes(),
                        "socket_buffers": sock_bufs,
                    }
                )
                checkpoint("after_case", label)

        # 4. Prepared statement (PQprepare + PQexecPrepared) text vs binary on 512 rows
        stmt_name = f"s_m16_{protocol.replace('.', '_')}"
        prep_sql = (
            f"SELECT id, n, big, body, tag FROM public.{ladder_table} "
            f"WHERE id <= 512 ORDER BY id"
        )
        prep_res = pq.PQprepare(
            conn, stmt_name.encode("utf-8"), prep_sql.encode("utf-8"), 0, None
        )
        try:
            assert prep_res and int(pq.PQresultStatus(prep_res)) == PGRES_COMMAND_OK, (
                f"PQprepare failed: {pq.error_message(conn)}"
            )
        finally:
            if prep_res:
                pq.PQclear(prep_res)

        expected_512 = [expected_ladder_row(i) for i in range(1, 513)]
        expected_512_digest = canonical_rows_digest(expected_512)
        for fmt_name, fmt_code in (("text", 0), ("binary", 1)):
            label = f"libpq_{protocol}_prepared_512_{fmt_name}"
            checkpoint("before_case", label)
            tracemalloc.reset_peak()
            t0 = time.perf_counter_ns()
            res = pq.PQexecPrepared(
                conn, stmt_name.encode("utf-8"), 0, None, None, None, fmt_code
            )
            t_done = time.perf_counter_ns()
            try:
                assert res and int(pq.PQresultStatus(res)) == PGRES_TUPLES_OK, (
                    label,
                    pq.error_message(conn),
                )
                assert pq.PQcmdStatus(res).decode("utf-8") == "SELECT 512"
                assert_result_metadata(pq, res, fmt_code, label)
                pg_res_mem = int(result_mem_fn(res))
                rows, payload_bytes = extract_canonical_rows(pq, res, fmt_code)
                assert rows == expected_512, f"{label}: prepared content mismatch"
                actual_digest = canonical_rows_digest(rows)
                assert actual_digest == expected_512_digest
            finally:
                if res:
                    pq.PQclear(res)
            _, py_peak = tracemalloc.get_traced_memory()
            assert pq.transaction_status(conn) == PQTRANS_IDLE
            measurements.append(
                {
                    "case_id": label,
                    "protocol": protocol,
                    "pid": pid,
                    "mode": "extended_exec_prepared",
                    "format": fmt_name,
                    "rows": 512,
                    "payload_bytes": payload_bytes,
                    "digest_sha256": actual_digest,
                    "first_row_latency_ns": max(1, t_done - t0),
                    "total_latency_ns": max(1, t_done - t0),
                    "client_pgresult_mem_bytes": pg_res_mem,
                    "client_py_tracemalloc_peak_bytes": py_peak,
                    "client_ru_maxrss_bytes": ru_maxrss_bytes(),
                    "socket_buffers": sock_bufs,
                }
            )
            checkpoint("after_case", label)

        dealloc_res = pq.PQexec(conn, f"DEALLOCATE {stmt_name}".encode("utf-8"))
        try:
            assert (
                dealloc_res and int(pq.PQresultStatus(dealloc_res)) == PGRES_COMMAND_OK
            ), f"DEALLOCATE failed: {pq.error_message(conn)}"
        finally:
            if dealloc_res:
                pq.PQclear(dealloc_res)
    finally:
        if conn is not None:
            pq.finish(conn)
    checkpoint("after_proto_close", protocol)


def main() -> None:
    if len(sys.argv) != 5:
        raise SystemExit(
            "usage: pg_lifecycle_16.py <pg_port> <database> <ladder_table> <wide_table>"
        )
    port = int(sys.argv[1])
    database = sys.argv[2]
    ladder_table = sys.argv[3]
    wide_table = sys.argv[4]

    lib_path = resolve_libpq_library()
    for key in list(os.environ):
        if key.startswith("PG") and key != "PG_LIBPQ_LIBRARY":
            del os.environ[key]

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
            run_protocol_measurements(
                pq,
                full_proto_fn,
                result_mem_fn,
                socket_fn,
                single_row_fn,
                port,
                database,
                ladder_table,
                wide_table,
                protocol,
                measurements,
            )

        summary = {
            "libpq_version": lib_ver,
            "cases": len(measurements),
            "unique_cases": len({m["case_id"] for m in measurements}),
            "client_final_ru_maxrss_bytes": ru_maxrss_bytes(),
            "measurements": measurements,
        }
        print(
            f"PG_LIFECYCLE_16_SUMMARY {json.dumps(summary, sort_keys=True)}",
            flush=True,
        )
    finally:
        tracemalloc.stop()


if __name__ == "__main__":
    main()
