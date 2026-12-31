# Copyright 2026 AsterSQL.
"""Task 17 (pg_lifecycle_17): Real libpq 18 admission, input & object budget probe.

Measures client-side latency, libpq PGresult memory (`PQresultMemorySize`),
Python allocation peak (`tracemalloc`), client process RSS (`ru_maxrss`), and
OS socket buffers (`SO_RCVBUF`/`SO_SNDBUF`) across PostgreSQL protocols 3.0 and
3.2 while coordinating server-side admission, input-frame, pipeline-inflight,
and statement/portal object snapshots through stdout/stdin checkpoints:
  1. Baseline authenticated connection + real SELECT value/NULL/metadata verify.
  2. Large SQL text (64 KiB `PQexec`) and parameter ladder (`PQexecParams` with
     NULL, empty string, UTF-8 multibyte, and 64 KiB text payload).
  3. Named prepared statement ladder (`PQprepare` x 16 with ~2 KiB SQL each +
     `PQexecPrepared` verification + `DEALLOCATE` symmetric release).
  4. Real libpq pipeline mode (`PQenterPipelineMode` + 16x `PQsendQueryPrepared`
     with 2 KiB parameter + `PQpipelineSync` + `PQgetResult` drain +
     `PQexitPipelineMode`) proving Sync-bounded in-flight accumulation & reset.
  5. Concurrent authenticated libpq connections (4 simultaneous sessions
     executing real SELECTs, held open at checkpoint, then cleanly closed).

Usage:
    python3 -E pg_lifecycle_17.py <pg_port> <database> <probe_table>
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

PGRES_PIPELINE_SYNC = 10
OID_INT4 = 23
OID_TEXT = 25
OID_VARCHAR = 1043
EXPECTED_PROBE_NAMES = ["id", "n", "label", "payload"]
EXPECTED_PROBE_OIDS = [OID_INT4, OID_INT4, OID_VARCHAR, OID_TEXT]
EXPECTED_PROBE_SIZES = [4, 4, -1, -1]
EXPECTED_PROBE_MODS = [-1, -1, 68, -1]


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
    parts = ["PG_LIFECYCLE_17_CP", name] + [str(arg) for arg in args]
    print(" ".join(parts), flush=True)
    line = sys.stdin.readline()
    assert line.strip() == "continue", (
        f"unexpected checkpoint reply for {name}: {line!r}"
    )


def ru_maxrss_bytes() -> int:
    raw = int(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)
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


def expected_probe_rows() -> list[list[bytes | None]]:
    return [
        [b"1", b"101", b"alpha", b"payload-alpha-01"],
        [b"2", None, None, None],
        [b"3", b"0", b"", b""],
        [
            b"4",
            b"-42",
            "标签-é-04".encode("utf-8"),
            "多字节内容 café\tline2\n😀".encode("utf-8"),
        ],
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


def extract_text_rows(pq: LibpqClient, res: Any) -> list[list[bytes | None]]:
    ntuples = int(pq.PQntuples(res))
    nfields = int(pq.PQnfields(res))
    rows: list[list[bytes | None]] = []
    for r in range(ntuples):
        row: list[bytes | None] = []
        for col in range(nfields):
            if int(pq.PQgetisnull(res, r, col)) != 0:
                row.append(None)
            else:
                length = int(pq.PQgetlength(res, r, col))
                ptr = pq.PQgetvalue(res, r, col)
                row.append(c.string_at(ptr, length) if length > 0 else b"")
        rows.append(row)
    return rows


def assert_probe_metadata(pq: LibpqClient, res: Any, label: str) -> None:
    nfields = int(pq.PQnfields(res))
    assert nfields == 4, (label, nfields)
    for col in range(4):
        name = pq.PQfname(res, col).decode("utf-8")
        oid = int(pq.PQftype(res, col))
        size = int(pq.PQfsize(res, col))
        mod = int(pq.PQfmod(res, col))
        fmt = int(pq.PQfformat(res, col))
        assert name == EXPECTED_PROBE_NAMES[col], (label, col, name)
        assert oid == EXPECTED_PROBE_OIDS[col], (label, col, oid)
        assert size == EXPECTED_PROBE_SIZES[col], (label, col, size)
        assert mod == EXPECTED_PROBE_MODS[col], (label, col, mod)
        assert fmt == 0, (label, col, fmt)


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
    enter_pipeline_fn: Any,
    exit_pipeline_fn: Any,
    pipeline_sync_fn: Any,
    send_prepared_fn: Any,
    port: int,
    database: str,
    probe_table: str,
    protocol: str,
    measurements: list[dict[str, Any]],
) -> None:
    expected_rows = expected_probe_rows()
    expected_digest = canonical_rows_digest(expected_rows)
    conn = None
    try:
        conn = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid = pq.backend_pid(conn)
        sock_bufs = read_socket_buffers(int(socket_fn(conn)))

        # 1. Baseline authenticated SELECT verifying values, NULLs, and metadata.
        label = f"libpq_{protocol}_baseline_select"
        checkpoint("before_case", label)
        sql = f"SELECT id, n, label, payload FROM public.{probe_table} ORDER BY id"
        tracemalloc.reset_peak()
        t0 = time.perf_counter_ns()
        res = pq.PQexec(conn, sql.encode("utf-8"))
        t1 = time.perf_counter_ns()
        try:
            assert res and int(pq.PQresultStatus(res)) == PGRES_TUPLES_OK, (
                label,
                pq.error_message(conn),
            )
            assert_probe_metadata(pq, res, label)
            rows = extract_text_rows(pq, res)
            assert rows == expected_rows, (label, rows)
            actual_digest = canonical_rows_digest(rows)
            assert actual_digest == expected_digest
            pg_res_mem = int(result_mem_fn(res))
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
                "kind": "baseline_select",
                "digest_sha256": actual_digest,
                "total_latency_ns": max(1, t1 - t0),
                "client_pgresult_mem_bytes": pg_res_mem,
                "client_py_tracemalloc_peak_bytes": py_peak,
                "client_ru_maxrss_bytes": ru_maxrss_bytes(),
                "socket_buffers": sock_bufs,
            }
        )
        checkpoint("after_case", label)

        # 2. Large SQL text (64 KiB) via PQexec.
        label = f"libpq_{protocol}_large_sql_64k"
        checkpoint("before_case", label)
        pad_len = 65536
        pad = "a" * pad_len
        large_sql = (
            f"SELECT id, n, label, payload FROM public.{probe_table} "
            f"WHERE id = 1 /* {pad} */"
        )
        tracemalloc.reset_peak()
        t0 = time.perf_counter_ns()
        res = pq.PQexec(conn, large_sql.encode("utf-8"))
        t1 = time.perf_counter_ns()
        try:
            assert res and int(pq.PQresultStatus(res)) == PGRES_TUPLES_OK, (
                label,
                pq.error_message(conn),
            )
            assert_probe_metadata(pq, res, label)
            rows = extract_text_rows(pq, res)
            assert rows == [expected_rows[0]], (label, rows)
            pg_res_mem = int(result_mem_fn(res))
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
                "kind": "large_sql",
                "sql_bytes": len(large_sql.encode("utf-8")),
                "total_latency_ns": max(1, t1 - t0),
                "client_pgresult_mem_bytes": pg_res_mem,
                "client_py_tracemalloc_peak_bytes": py_peak,
                "client_ru_maxrss_bytes": ru_maxrss_bytes(),
                "socket_buffers": sock_bufs,
            }
        )
        checkpoint("after_case", label)

        # 3. Parameterized input ladder: NULL, empty, UTF-8 multibyte, and 64 KiB text.
        param_cases: list[tuple[str, str | None, str | None]] = [
            ("null_param", None, None),
            ("empty_param", "", "0"),
            ("utf8_param", "多字节参数-café-😀", "42"),
            ("large_param_64k", "P" * 65536, "65536"),
        ]
        for suffix, p_text, p_int in param_cases:
            label = f"libpq_{protocol}_{suffix}"
            checkpoint("before_case", label)
            oid_arr = (c.c_uint * 2)(OID_TEXT, OID_INT4)
            n, val_ptrs, len_arr, fmt_arr, _keep = pq._pack_params(
                [p_text, p_int], None, [0, 0]
            )
            tracemalloc.reset_peak()
            t0 = time.perf_counter_ns()
            res = pq.PQexecParams(
                conn,
                b"SELECT $1::text AS p1, $2::integer AS p2",
                n,
                oid_arr,
                val_ptrs,
                len_arr,
                fmt_arr,
                0,
            )
            t1 = time.perf_counter_ns()
            try:
                assert res and int(pq.PQresultStatus(res)) == PGRES_TUPLES_OK, (
                    label,
                    pq.error_message(conn),
                )
                assert int(pq.PQnfields(res)) == 2
                assert int(pq.PQftype(res, 0)) == OID_TEXT
                assert int(pq.PQftype(res, 1)) == OID_INT4
                rows = extract_text_rows(pq, res)
                exp_text = None if p_text is None else p_text.encode("utf-8")
                exp_int = None if p_int is None else p_int.encode("utf-8")
                assert rows == [[exp_text, exp_int]], (label, len(rows))
                pg_res_mem = int(result_mem_fn(res))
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
                    "kind": "exec_params",
                    "param_bytes": 0 if p_text is None else len(p_text.encode("utf-8")),
                    "total_latency_ns": max(1, t1 - t0),
                    "client_pgresult_mem_bytes": pg_res_mem,
                    "client_py_tracemalloc_peak_bytes": py_peak,
                    "client_ru_maxrss_bytes": ru_maxrss_bytes(),
                    "socket_buffers": sock_bufs,
                }
            )
            checkpoint("after_case", label)

        # 4. Named prepared statement ladder (16 statements x ~2 KiB SQL) + DEALLOCATE.
        stmt_count = 16
        label = f"libpq_{protocol}_named_statements_{stmt_count}"
        checkpoint("before_case", label)
        tracemalloc.reset_peak()
        t0 = time.perf_counter_ns()
        oid_arr = (c.c_uint * 1)(OID_INT4)
        stmt_sql_pad = "s" * 2048
        for i in range(stmt_count):
            stmt_name = f"s_lpq_{i}"
            stmt_sql = (
                f"SELECT id, n, label, payload FROM public.{probe_table} "
                f"WHERE id = $1 /* stmt-{i}-{stmt_sql_pad} */"
            )
            res = pq.PQprepare(
                conn,
                stmt_name.encode("utf-8"),
                stmt_sql.encode("utf-8"),
                1,
                oid_arr,
            )
            try:
                assert res and int(pq.PQresultStatus(res)) == PGRES_COMMAND_OK, (
                    label,
                    stmt_name,
                    pq.error_message(conn),
                )
            finally:
                if res:
                    pq.PQclear(res)
        # Verify real execution on first and last prepared statement.
        for idx in (0, stmt_count - 1):
            stmt_name = f"s_lpq_{idx}"
            n, val_ptrs, len_arr, fmt_arr, _keep = pq._pack_params(["1"], None, [0])
            res = pq.PQexecPrepared(
                conn, stmt_name.encode("utf-8"), n, val_ptrs, len_arr, fmt_arr, 0
            )
            try:
                assert res and int(pq.PQresultStatus(res)) == PGRES_TUPLES_OK, (
                    label,
                    stmt_name,
                    pq.error_message(conn),
                )
                assert_probe_metadata(pq, res, f"{label}_{stmt_name}")
                rows = extract_text_rows(pq, res)
                assert rows == [expected_rows[0]], (label, stmt_name, rows)
            finally:
                if res:
                    pq.PQclear(res)
        t1 = time.perf_counter_ns()
        _, py_peak = tracemalloc.get_traced_memory()
        checkpoint("after_named_stmts", label, stmt_count)

        # Deallocate all named statements and verify symmetric release.
        for i in range(stmt_count):
            stmt_name = f"s_lpq_{i}"
            res = pq.PQexec(conn, f"DEALLOCATE {stmt_name}".encode("utf-8"))
            try:
                assert res and int(pq.PQresultStatus(res)) == PGRES_COMMAND_OK, (
                    label,
                    stmt_name,
                    pq.error_message(conn),
                )
            finally:
                if res:
                    pq.PQclear(res)
        assert pq.transaction_status(conn) == PQTRANS_IDLE
        measurements.append(
            {
                "case_id": label,
                "protocol": protocol,
                "pid": pid,
                "kind": "named_statements",
                "statement_count": stmt_count,
                "total_latency_ns": max(1, t1 - t0),
                "client_py_tracemalloc_peak_bytes": py_peak,
                "client_ru_maxrss_bytes": ru_maxrss_bytes(),
                "socket_buffers": sock_bufs,
            }
        )
        checkpoint("after_deallocate", label)

        # 5. Real libpq pipeline mode: 16x PQsendQueryPrepared (2 KiB arg each) + PQpipelineSync.
        pipe_batch = 16
        label = f"libpq_{protocol}_pipeline_{pipe_batch}"
        oid_arr = (c.c_uint * 1)(OID_TEXT)
        prep_res = pq.PQprepare(
            conn, b"s_lpq_pipe", b"SELECT $1::text AS p1", 1, oid_arr
        )
        try:
            assert prep_res and int(pq.PQresultStatus(prep_res)) == PGRES_COMMAND_OK, (
                label,
                pq.error_message(conn),
            )
        finally:
            if prep_res:
                pq.PQclear(prep_res)

        checkpoint("before_case", label)
        tracemalloc.reset_peak()
        t0 = time.perf_counter_ns()
        assert int(enter_pipeline_fn(conn)) == 1, (
            f"{label}: PQenterPipelineMode failed: {pq.error_message(conn)}"
        )
        pipe_payloads: list[str] = []
        try:
            for idx in range(pipe_batch):
                payload = f"pipe-{idx:02d}-" + ("q" * 2048)
                pipe_payloads.append(payload)
                n, val_ptrs, len_arr, fmt_arr, _keep = pq._pack_params(
                    [payload], None, [0]
                )
                sent = int(
                    send_prepared_fn(
                        conn,
                        b"s_lpq_pipe",
                        n,
                        val_ptrs,
                        len_arr,
                        fmt_arr,
                        0,
                    )
                )
                assert sent == 1, (
                    f"{label}: PQsendQueryPrepared[{idx}] failed: {pq.error_message(conn)}"
                )
            assert int(pipeline_sync_fn(conn)) == 1, (
                f"{label}: PQpipelineSync failed: {pq.error_message(conn)}"
            )
            assert int(pq.PQflush(conn)) != -1, (
                f"{label}: PQflush failed: {pq.error_message(conn)}"
            )
            for idx in range(pipe_batch):
                res = pq.PQgetResult(conn)
                assert res, f"{label}: missing PGresult for batch item {idx}"
                try:
                    assert int(pq.PQresultStatus(res)) == PGRES_TUPLES_OK, (
                        label,
                        idx,
                        int(pq.PQresultStatus(res)),
                        pq.error_message(conn),
                    )
                    rows = extract_text_rows(pq, res)
                    assert rows == [[pipe_payloads[idx].encode("utf-8")]], (
                        label,
                        idx,
                    )
                finally:
                    pq.PQclear(res)
                sep = pq.PQgetResult(conn)
                assert not sep, f"{label}: expected NULL separator after item {idx}"
            sync_res = pq.PQgetResult(conn)
            assert sync_res, f"{label}: missing PGRES_PIPELINE_SYNC result"
            try:
                assert int(pq.PQresultStatus(sync_res)) == PGRES_PIPELINE_SYNC, (
                    label,
                    int(pq.PQresultStatus(sync_res)),
                )
            finally:
                pq.PQclear(sync_res)
        finally:
            assert int(exit_pipeline_fn(conn)) == 1, (
                f"{label}: PQexitPipelineMode failed: {pq.error_message(conn)}"
            )
        t1 = time.perf_counter_ns()
        _, py_peak = tracemalloc.get_traced_memory()
        assert pq.transaction_status(conn) == PQTRANS_IDLE
        measurements.append(
            {
                "case_id": label,
                "protocol": protocol,
                "pid": pid,
                "kind": "libpq_pipeline",
                "batch_size": pipe_batch,
                "total_param_bytes": sum(len(p.encode("utf-8")) for p in pipe_payloads),
                "total_latency_ns": max(1, t1 - t0),
                "client_py_tracemalloc_peak_bytes": py_peak,
                "client_ru_maxrss_bytes": ru_maxrss_bytes(),
                "socket_buffers": sock_bufs,
            }
        )
        checkpoint("after_case", label)

        dealloc_res = pq.PQexec(conn, b"DEALLOCATE s_lpq_pipe")
        try:
            assert dealloc_res and int(pq.PQresultStatus(dealloc_res)) == PGRES_COMMAND_OK
        finally:
            if dealloc_res:
                pq.PQclear(dealloc_res)
    finally:
        if conn:
            pq.finish(conn)
    checkpoint("after_proto_close", protocol)


def run_concurrent_connections(
    pq: LibpqClient,
    full_proto_fn: Any,
    socket_fn: Any,
    port: int,
    database: str,
    probe_table: str,
    protocol: str,
    count: int,
    measurements: list[dict[str, Any]],
) -> None:
    label = f"libpq_{protocol}_concurrent_auth_{count}"
    expected_rows = expected_probe_rows()
    conns: list[Any] = []
    pids: list[int] = []
    checkpoint("before_case", label)
    t0 = time.perf_counter_ns()
    try:
        for _ in range(count):
            c_obj = connect_libpq(pq, full_proto_fn, port, database, protocol)
            conns.append(c_obj)
            pids.append(pq.backend_pid(c_obj))
            res = pq.PQexec(
                c_obj,
                f"SELECT id, n, label, payload FROM public.{probe_table} ORDER BY id".encode(
                    "utf-8"
                ),
            )
            try:
                assert res and int(pq.PQresultStatus(res)) == PGRES_TUPLES_OK, (
                    label,
                    pq.error_message(c_obj),
                )
                assert extract_text_rows(pq, res) == expected_rows
            finally:
                if res:
                    pq.PQclear(res)
        t1 = time.perf_counter_ns()
        sock_bufs = read_socket_buffers(int(socket_fn(conns[0])))
        checkpoint("while_concurrent_auth", label, count)
    finally:
        for c_obj in conns:
            pq.finish(c_obj)
    measurements.append(
        {
            "case_id": label,
            "protocol": protocol,
            "pids": pids,
            "kind": "concurrent_auth",
            "concurrency": count,
            "total_latency_ns": max(1, t1 - t0),
            "client_ru_maxrss_bytes": ru_maxrss_bytes(),
            "socket_buffers": sock_bufs,
        }
    )
    checkpoint("after_concurrent_close", label)


def main() -> None:
    assert len(sys.argv) == 4, (
        "usage: pg_lifecycle_17.py <pg_port> <database> <probe_table>"
    )
    port = int(sys.argv[1])
    database = sys.argv[2]
    probe_table = sys.argv[3]

    library = resolve_libpq_library()
    pq = LibpqClient(library)
    libpq_ver = pq.lib_version()
    assert libpq_ver >= 180000, (
        f"libpq 18+ required, got PQlibVersion={libpq_ver} from {library}"
    )

    full_proto_fn = getattr(pq._lib, "PQfullProtocolVersion")
    full_proto_fn.restype = c.c_int
    full_proto_fn.argtypes = [c.c_void_p]

    result_mem_fn = getattr(pq._lib, "PQresultMemorySize")
    result_mem_fn.restype = c.c_size_t
    result_mem_fn.argtypes = [c.c_void_p]

    socket_fn = getattr(pq._lib, "PQsocket")
    socket_fn.restype = c.c_int
    socket_fn.argtypes = [c.c_void_p]

    enter_pipeline_fn = getattr(pq._lib, "PQenterPipelineMode")
    enter_pipeline_fn.restype = c.c_int
    enter_pipeline_fn.argtypes = [c.c_void_p]

    exit_pipeline_fn = getattr(pq._lib, "PQexitPipelineMode")
    exit_pipeline_fn.restype = c.c_int
    exit_pipeline_fn.argtypes = [c.c_void_p]

    pipeline_sync_fn = getattr(pq._lib, "PQpipelineSync")
    pipeline_sync_fn.restype = c.c_int
    pipeline_sync_fn.argtypes = [c.c_void_p]

    send_prepared_fn = getattr(pq._lib, "PQsendQueryPrepared")
    send_prepared_fn.restype = c.c_int
    send_prepared_fn.argtypes = [
        c.c_void_p,
        c.c_char_p,
        c.c_int,
        c.POINTER(c.c_void_p),
        c.POINTER(c.c_int),
        c.POINTER(c.c_int),
        c.c_int,
    ]

    tracemalloc.start()
    measurements: list[dict[str, Any]] = []
    for protocol in ("3.0", "3.2"):
        run_protocol_measurements(
            pq,
            full_proto_fn,
            result_mem_fn,
            socket_fn,
            enter_pipeline_fn,
            exit_pipeline_fn,
            pipeline_sync_fn,
            send_prepared_fn,
            port,
            database,
            probe_table,
            protocol,
            measurements,
        )
        run_concurrent_connections(
            pq,
            full_proto_fn,
            socket_fn,
            port,
            database,
            probe_table,
            protocol,
            4,
            measurements,
        )

    summary = {
        "libpq_library": library,
        "libpq_version": libpq_ver,
        "cases": len(measurements),
        "unique_cases": len({m["case_id"] for m in measurements}),
        "client_ru_maxrss_bytes": ru_maxrss_bytes(),
        "measurements": measurements,
    }
    print("PG_LIFECYCLE_17_SUMMARY " + json.dumps(summary, sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
