# Copyright 2026 AsterSQL.
"""Task 36 (pg_lifecycle_36): Real libpq 18 COPY-OUT SEND slow-read, budget
boundary, and blocked-send cancel/EOF/shutdown probe.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections using PQexec /
PQprepare / PQexecPrepared / PQgetCopyData / PQfreemem / PQgetResult /
PQgetCancel / PQcancel / PQfreeCancel / PQsocket / setsockopt(SO_RCVBUF)
against AsterSQL's COPY-OUT SEND paths:
  1. Real OS kernel blocked-send slow-read pause/resume (NO synthetic pause
     hook; SO_SNDBUF=16 KiB on server, SO_RCVBUF=16 KiB on client):
     - Simple Q Table Text and Extended Query CSV HEADER over 96 x 32 KiB rows
       (~3 MiB total).
     - Client reads complete prefix `d` chunks via PQgetCopyData, pauses until
       Rust confirms genuine kernel send-buffer stall (`active_writing_frames>=1`,
       `current_write_stall_nanos>=50ms`, `write_backpressure_events>=1`) and
       bounded buffered memory (`<= max_buffered_bytes`), holds 250 ms while
       observer B queries S0, then resumes paced slow-reading to completion.
     - Verifies complete SHA-256 digest, zero split/corrupted rows, `COPY 96`,
       and clean resource convergence.
  2. Oversized COPY row (`L+1` on `max_row_bytes`) and cumulative output limit
     (`L+1` on `max_total_output_bytes`) inside explicit TX (`BEGIN` + `UPDATE`):
     - Reads valid prefix `d` chunks via PQgetCopyData; overflowing row is
       rejected safely with SQLSTATE `54000` WITHOUT arbitrarily splitting the
       COPY row and WITHOUT emitting `PGRES_COMMAND_OK` / `COPY n`.
     - Verifies `PQTRANS_INERROR` -> `SELECT 1` (`25P02`) -> `ROLLBACK` ->
       `PQTRANS_IDLE`, B lock probe + S0, accounting cleared, and same-connection
       healthy COPY OUT recovery.
  3. CleanBoundary blocked-send `PQcancel` (Extended Query explicit TX):
     - Receives 2 complete `d` chunks, server blocks cleanly at frame #3
       (`written == 0`), independent `PQcancel` produces `PGRES_FATAL_ERROR`
       with SQLSTATE `57014` (no extra `d`, no `COPY n`), `E` -> `25P02` ->
       `ROLLBACK` -> B lock probe + same-connection recovery.
  4. PartialFrame half-frame blocked-send `PQcancel` (Simple Q explicit TX
     Binary):
     - Receives 2 complete `d` chunks, server writes partial prefix of frame #3
       and blocks; `PQcancel` closes immediately WITHOUT appending `57014` or
       `COPY n`; B lock probe proves rollback & lock release; fresh A2 recovers.
  5. Real OS kernel blocked-send peer EOF (`shutdown(SHUT_RDWR)`, NO synthetic
     pause hook) in explicit TX:
     - Client tunes SO_RCVBUF=16 KiB, reads 2 complete `d` chunks, pauses until
       Rust confirms genuine OS kernel stall, then disconnects via SHUT_RDWR.
     - Never reports `COPY n`; Rust confirms prompt wakeup via `is_peer_alive()`
       and zero-leak reclaim; B lock probe proves rollback & lock release.
  6. Dedicated server shutdown (`server.close()`) during real OS kernel
     blocked-send (across 3.0 & 3.2):
     - Server shuts down promptly to all-zero resources & refuses listeners;
       client never reports `COPY n`; B lock probe + fresh A2 recovery succeed.

Usage:
    python3 -E pg_lifecycle_36.py <pg_port> <sh30_port> <sh32_port> <db> \
        <large_table> <bounds_table> <expected_text_sha256> <expected_csv_sha256> \
        <oversized_row_limit> <cum_output_limit>
"""
from __future__ import annotations

import ctypes as c
import ctypes.util
import hashlib
import json
import os
from pathlib import Path
import signal
import socket as pysocket
import sys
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
    LibpqClient,
    observe,
)

PGRES_COPY_OUT = 3
OID_INT4 = 23
OID_TEXT = 25
LARGE_TOTAL_ROWS = 96
TUNED_BUF_BYTES = 16 * 1024
PAUSE_HOLD_SEC = 0.25

BOUNDS_S0_SAMPLE = [
    ["1", "small_1"],
    ["2", None],
    ["3", "é_utf8"],
    ["4", "tail"],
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
    parts = ["PG_LIFECYCLE_36_CP", name] + [str(arg) for arg in args]
    print(" ".join(parts), flush=True)
    line = sys.stdin.readline()
    assert line.strip() == "continue", (
        f"unexpected checkpoint reply for {name}: {line!r}"
    )


def tune_socket_rcvbuf(libc_setsockopt: Any, fd: int, size_bytes: int) -> None:
    val = c.c_int(size_bytes)
    rc = int(
        libc_setsockopt(
            fd,
            pysocket.SOL_SOCKET,
            pysocket.SO_RCVBUF,
            c.byref(val),
            c.sizeof(val),
        )
    )
    assert rc == 0, f"setsockopt(SO_RCVBUF={size_bytes}) failed rc={rc}"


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
        f"protocol {protocol}: expected PQfullProtocolVersion={expected_full}, "
        f"got {actual_full}"
    )
    assert pq.transaction_status(conn) == PQTRANS_IDLE
    return conn


def assert_command_ok(
    obs: dict[str, Any],
    expected_command: str,
    label: str,
) -> None:
    assert obs["status"] == PGRES_COMMAND_OK, (label, obs)
    assert obs["command"] == expected_command, (label, obs)


def assert_fatal_error(
    obs: dict[str, Any],
    expected_sqlstate: str,
    label: str,
    substr: str | None = None,
) -> None:
    assert obs["status"] == PGRES_FATAL_ERROR, (label, obs)
    assert obs["errors"]["S"] == "ERROR", (label, obs)
    assert obs["errors"]["C"] == expected_sqlstate, (label, obs)
    assert obs["command"] == "", (label, obs)
    if substr is not None:
        assert substr in obs["errors"]["M"], (label, substr, obs["errors"]["M"])


def fetch_bounds_sample(
    pq: LibpqClient,
    conn: Any,
    bounds_table: str,
    label: str,
) -> list[list[str | None]]:
    obs = observe(
        pq,
        pq.exec_simple(
            conn,
            f"SELECT id, label FROM public.{bounds_table} ORDER BY id",
        ),
    )
    assert obs["status"] == PGRES_TUPLES_OK, (label, obs)
    fields = obs["fields"]
    assert [f["name"] for f in fields] == ["id", "label"], (label, fields)
    assert fields[0]["oid"] == OID_INT4 and fields[0]["size"] == 4, (label, fields[0])
    assert fields[1]["oid"] == OID_TEXT and fields[1]["size"] == -1, (label, fields[1])
    return obs["rows_text"]


def fetch_large_sample(
    pq: LibpqClient,
    conn: Any,
    large_table: str,
    label: str,
) -> list[list[str | None]]:
    obs = observe(
        pq,
        pq.exec_simple(
            conn,
            f"SELECT id, v, label FROM public.{large_table} WHERE id <= 4 ORDER BY id",
        ),
    )
    assert obs["status"] == PGRES_TUPLES_OK, (label, obs)
    fields = obs["fields"]
    assert [f["name"] for f in fields] == ["id", "v", "label"], (label, fields)
    assert fields[0]["oid"] == OID_INT4 and fields[0]["size"] == 4, (label, fields[0])
    assert fields[1]["oid"] == OID_INT4 and fields[1]["size"] == 4, (label, fields[1])
    assert fields[2]["oid"] == OID_TEXT and fields[2]["size"] == -1, (label, fields[2])
    return obs["rows_text"]


LARGE_S0_SAMPLE = [
    ["1", "10", "row_001"],
    ["2", "20", None],
    ["3", "30", ""],
    ["4", "40", "é_utf8"],
]


def get_copy_chunk(
    get_copy_fn: Any,
    freemem_fn: Any,
    conn: Any,
) -> tuple[int, bytes]:
    buf_ptr = c.c_void_p()
    rc = int(get_copy_fn(conn, c.byref(buf_ptr), 0))
    try:
        if rc > 0:
            assert buf_ptr.value, "PQgetCopyData returned >0 with NULL buffer"
            return rc, c.string_at(buf_ptr.value, rc)
        return rc, b""
    finally:
        if buf_ptr.value:
            freemem_fn(buf_ptr.value)


def drain_copy_chunks(
    get_copy_fn: Any,
    freemem_fn: Any,
    conn: Any,
    pace_every: int = 0,
    pace_sleep_sec: float = 0.0,
) -> tuple[list[bytes], int]:
    chunks: list[bytes] = []
    while True:
        rc, chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn)
        if rc > 0:
            chunks.append(chunk)
            if pace_every > 0 and len(chunks) % pace_every == 0:
                time.sleep(pace_sleep_sec)
        else:
            return chunks, rc


def drain_results(pq: LibpqClient, conn: Any) -> list[dict[str, Any]]:
    results: list[dict[str, Any]] = []
    while True:
        res = pq.PQgetResult(conn)
        if not res:
            break
        results.append(observe(pq, res))
    return results


def start_copy_out(
    pq: LibpqClient,
    conn: Any,
    sql: str,
    mode: str,
    stmt_name: str | None,
    label: str,
) -> dict[str, Any]:
    if mode == "simple":
        init = observe(pq, pq.exec_simple(conn, sql))
    elif mode == "extended":
        assert stmt_name is not None
        prep = observe(
            pq,
            pq.PQprepare(
                conn, stmt_name.encode("utf-8"), sql.encode("utf-8"), 0, None
            ),
        )
        assert_command_ok(prep, "", f"{label}: prepare")
        init = observe(
            pq,
            pq.PQexecPrepared(
                conn, stmt_name.encode("utf-8"), 0, None, None, None, 0
            ),
        )
    else:
        raise ValueError(f"unsupported mode: {mode}")
    assert init["status"] == PGRES_COPY_OUT, (label, init)
    return init


def issue_pq_cancel(pq: LibpqClient, conn: Any, label: str) -> None:
    cancel_obj = pq.PQgetCancel(conn)
    assert cancel_obj, f"{label}: PQgetCancel returned NULL"
    try:
        errbuf = c.create_string_buffer(256)
        ok = bool(pq.PQcancel(cancel_obj, errbuf, len(errbuf)))
        assert ok, f"{label}: PQcancel failed: {errbuf.value!r}"
    finally:
        pq.PQfreeCancel(cancel_obj)


def verify_b_lock_and_s0_bounds(
    pq: LibpqClient,
    conn_b: Any,
    bounds_table: str,
    label: str,
) -> None:
    assert (
        fetch_bounds_sample(pq, conn_b, bounds_table, f"{label}: b_bounds_s0")
        == BOUNDS_S0_SAMPLE
    )
    assert_command_ok(
        observe(pq, pq.exec_simple(conn_b, "BEGIN")), "BEGIN", f"{label}: b_begin"
    )
    assert_command_ok(
        observe(
            pq,
            pq.exec_simple(
                conn_b,
                f"UPDATE public.{bounds_table} SET label = 'probe_b' WHERE id = 1",
            ),
        ),
        "UPDATE 1",
        f"{label}: b_upd",
    )
    assert_command_ok(
        observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
        "ROLLBACK",
        f"{label}: b_rb",
    )
    assert pq.transaction_status(conn_b) == PQTRANS_IDLE


def verify_b_lock_and_s0_large(
    pq: LibpqClient,
    conn_b: Any,
    large_table: str,
    label: str,
) -> None:
    assert (
        fetch_large_sample(pq, conn_b, large_table, f"{label}: b_large_s0")
        == LARGE_S0_SAMPLE
    )
    assert_command_ok(
        observe(pq, pq.exec_simple(conn_b, "BEGIN")), "BEGIN", f"{label}: b_begin"
    )
    assert_command_ok(
        observe(
            pq,
            pq.exec_simple(
                conn_b,
                f"UPDATE public.{large_table} SET v = 9999 WHERE id = 1",
            ),
        ),
        "UPDATE 1",
        f"{label}: b_upd",
    )
    assert_command_ok(
        observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
        "ROLLBACK",
        f"{label}: b_rb",
    )
    assert pq.transaction_status(conn_b) == PQTRANS_IDLE


def verify_bounds_copy_out_recovery(
    pq: LibpqClient,
    get_copy_fn: Any,
    freemem_fn: Any,
    conn: Any,
    bounds_table: str,
    mode: str,
    stmt_name: str | None,
    label: str,
) -> None:
    sql = (
        f"COPY (SELECT id, label, payload FROM public.{bounds_table} ORDER BY id) "
        f"TO STDOUT WITH (FORMAT text)"
    )
    start_copy_out(pq, conn, sql, mode, stmt_name, f"{label}: rec_open")
    chunks, eof_rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn)
    assert eof_rc == -1, (label, eof_rc)
    assert len(chunks) == 4, (label, len(chunks))
    assert chunks[0] == b"1\tsmall_1\taaaa\n", (label, chunks[0])
    assert chunks[1] == b"2\t\\N\t\n", (label, chunks[1])
    assert chunks[2].startswith("3\té_utf8\t".encode("utf-8")) and chunks[2].endswith(
        b"\n"
    ), (label, len(chunks[2]))
    assert chunks[3] == b"4\ttail\tzzzz\n", (label, chunks[3])
    results = drain_results(pq, conn)
    assert len(results) == 1, (label, results)
    assert_command_ok(results[0], "COPY 4", f"{label}: rec_complete")
    assert pq.transaction_status(conn) == PQTRANS_IDLE


def verify_fresh_a2_recovery(
    pq: LibpqClient,
    full_proto_fn: Any,
    get_copy_fn: Any,
    freemem_fn: Any,
    port: int,
    database: str,
    bounds_table: str,
    protocol: str,
    mode: str,
    stmt_name: str | None,
    label: str,
) -> None:
    conn_a2 = connect_libpq(pq, full_proto_fn, port, database, protocol)
    try:
        verify_bounds_copy_out_recovery(
            pq, get_copy_fn, freemem_fn, conn_a2, bounds_table, mode, stmt_name, label
        )
    finally:
        pq.finish(conn_a2)


def run_protocol_suite(
    pq: LibpqClient,
    full_proto_fn: Any,
    get_copy_fn: Any,
    freemem_fn: Any,
    pq_socket_fn: Any,
    libc_shutdown: Any,
    libc_setsockopt: Any,
    port: int,
    shutdown_port: int,
    database: str,
    large_table: str,
    bounds_table: str,
    expected_text_sha256: str,
    expected_csv_sha256: str,
    oversized_row_limit: int,
    cum_output_limit: int,
    protocol: str,
) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    proto_tag = protocol.replace(".", "_")

    copy_large_query_text_sql = (
        f"COPY (SELECT id, v, label, payload FROM public.{large_table} ORDER BY id) "
        f"TO STDOUT WITH (FORMAT text)"
    )
    copy_large_query_csv_sql = (
        f"COPY (SELECT id, v, label, payload FROM public.{large_table} ORDER BY id) "
        f"TO STDOUT WITH (FORMAT csv, HEADER true)"
    )
    copy_bounds_query_text_sql = (
        f"COPY (SELECT id, label, payload FROM public.{bounds_table} ORDER BY id) "
        f"TO STDOUT WITH (FORMAT text)"
    )
    copy_bounds_table_bin_sql = (
        f"COPY public.{bounds_table} (id, label, payload) TO STDOUT WITH (FORMAT binary)"
    )

    conn_b = None
    conn_slow = None
    conn_a = None
    conn_partial = None
    conn_eof = None
    conn_sh = None
    try:
        conn_b = connect_libpq(pq, full_proto_fn, port, database, protocol)
        assert (
            fetch_large_sample(pq, conn_b, large_table, f"{protocol}/init_large_s0")
            == LARGE_S0_SAMPLE
        )
        assert (
            fetch_bounds_sample(pq, conn_b, bounds_table, f"{protocol}/init_bounds_s0")
            == BOUNDS_S0_SAMPLE
        )

        # ------------------------------------------------------------------
        # Case 1: Real OS kernel blocked-send slow-read pause/resume (Simple Q
        # Text & Extended Query CSV HEADER, NO synthetic server pause hook).
        # ------------------------------------------------------------------
        checkpoint("tune_sndbuf", TUNED_BUF_BYTES)
        conn_slow = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_slow = pq.backend_pid(conn_slow)
        slow_fd = int(pq_socket_fn(conn_slow))
        assert slow_fd >= 0
        tune_socket_rcvbuf(libc_setsockopt, slow_fd, TUNED_BUF_BYTES)

        # 1a: Simple Q Text slow-read pause/resume
        label = f"libpq_{protocol}_os_blocked_slow_read_text_pause_resume"
        start_copy_out(
            pq, conn_slow, copy_large_query_text_sql, "simple", None, label
        )
        prefix_chunks: list[bytes] = []
        for idx in range(3):
            rc, chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_slow)
            assert rc > 0 and chunk.endswith(b"\n"), (label, idx, rc)
            prefix_chunks.append(chunk)
        checkpoint("confirm_os_blocked", label, protocol, pid_slow, 50)
        assert (
            fetch_large_sample(pq, conn_b, large_table, f"{label}: b_during_stall")
            == LARGE_S0_SAMPLE
        )
        time.sleep(PAUSE_HOLD_SEC)
        rest_chunks, eof_rc = drain_copy_chunks(
            get_copy_fn, freemem_fn, conn_slow, pace_every=8, pace_sleep_sec=0.01
        )
        assert eof_rc == -1, (label, eof_rc)
        all_chunks = prefix_chunks + rest_chunks
        assert len(all_chunks) == LARGE_TOTAL_ROWS, (label, len(all_chunks))
        for idx, ch in enumerate(all_chunks):
            assert ch.endswith(b"\n") and ch.count(b"\t") == 3, (
                label,
                f"row #{idx} split or malformed",
            )
        actual_sha = hashlib.sha256(b"".join(all_chunks)).hexdigest()
        assert actual_sha == expected_text_sha256, (
            label,
            actual_sha,
            expected_text_sha256,
        )
        res = drain_results(pq, conn_slow)
        assert len(res) == 1
        assert_command_ok(res[0], f"COPY {LARGE_TOTAL_ROWS}", label)
        assert pq.transaction_status(conn_slow) == PQTRANS_IDLE
        checkpoint("verify_idle", label, protocol, 2)
        records.append({"case_id": label, "protocol": protocol, "sha256": actual_sha})

        # 1b: Extended Query CSV HEADER slow-read pause/resume
        label = f"libpq_{protocol}_os_blocked_slow_read_csv_ext_pause_resume"
        start_copy_out(
            pq,
            conn_slow,
            copy_large_query_csv_sql,
            "extended",
            f"st36_slow_csv_{proto_tag}",
            label,
        )
        csv_prefix: list[bytes] = []
        for idx in range(4):  # header + 3 rows
            rc, chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_slow)
            assert rc > 0 and chunk.endswith(b"\n"), (label, idx, rc)
            csv_prefix.append(chunk)
        assert csv_prefix[0] == b"id,v,label,payload\n", (label, csv_prefix[0])
        checkpoint("confirm_os_blocked", label, protocol, pid_slow, 50)
        time.sleep(PAUSE_HOLD_SEC)
        csv_rest, eof_rc = drain_copy_chunks(
            get_copy_fn, freemem_fn, conn_slow, pace_every=8, pace_sleep_sec=0.01
        )
        assert eof_rc == -1, (label, eof_rc)
        csv_all = csv_prefix + csv_rest
        assert len(csv_all) == LARGE_TOTAL_ROWS + 1, (label, len(csv_all))
        actual_csv_sha = hashlib.sha256(b"".join(csv_all)).hexdigest()
        assert actual_csv_sha == expected_csv_sha256, (
            label,
            actual_csv_sha,
            expected_csv_sha256,
        )
        res = drain_results(pq, conn_slow)
        assert len(res) == 1
        assert_command_ok(res[0], f"COPY {LARGE_TOTAL_ROWS}", label)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(conn_slow, f"DEALLOCATE st36_slow_csv_{proto_tag}"),
            ),
            "DEALLOCATE",
            f"{label}: deallocate",
        )
        pq.finish(conn_slow)
        conn_slow = None
        checkpoint("tune_sndbuf", 0)
        checkpoint("verify_idle", label, protocol, 1)
        records.append(
            {"case_id": label, "protocol": protocol, "sha256": actual_csv_sha}
        )

        # ------------------------------------------------------------------
        # Case 2: Oversized COPY row (`max_row_bytes` L+1) & Cumulative output
        # limit (`max_total_output_bytes` L+1) in explicit TX -> safe 54000
        # reject, never split row, failed prefix never counts as export success,
        # accounting cleared and same connection reusable.
        # ------------------------------------------------------------------
        conn_a = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_a = pq.backend_pid(conn_a)

        for budget_kind, limit_val, expected_prefix_rows, case_suffix in [
            ("row_limit", oversized_row_limit, 2, "oversized_row_54000"),
            ("total_output_limit", cum_output_limit, 3, "cumulative_output_54000"),
        ]:
            label = f"libpq_{protocol}_{case_suffix}"
            assert_command_ok(
                observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", label
            )
            assert_command_ok(
                observe(
                    pq,
                    pq.exec_simple(
                        conn_a,
                        f"UPDATE public.{bounds_table} SET label = 'dirty_1' WHERE id = 1",
                    ),
                ),
                "UPDATE 1",
                label,
            )
            checkpoint("install_budget", budget_kind, limit_val)
            start_copy_out(
                pq, conn_a, copy_bounds_query_text_sql, "simple", None, label
            )
            got_chunks, eof_rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_a)
            assert eof_rc == -1, (label, eof_rc)
            assert len(got_chunks) == expected_prefix_rows, (
                label,
                f"expected {expected_prefix_rows} valid unsplit prefix rows",
                len(got_chunks),
            )
            for ch in got_chunks:
                assert ch.endswith(b"\n"), (label, "prefix row must not be split", ch)
            results = drain_results(pq, conn_a)
            assert len(results) >= 1, (label, results)
            for r in results:
                assert r["status"] != PGRES_COMMAND_OK, (
                    label,
                    "failed prefix must NEVER report COPY n",
                    r,
                )
                assert not r["command"].startswith("COPY"), (label, r)
            assert_fatal_error(results[-1], "54000", label)
            checkpoint("install_budget", "clear", 0)

            assert pq.transaction_status(conn_a) == PQTRANS_INERROR, label
            assert_fatal_error(
                observe(pq, pq.exec_simple(conn_a, "SELECT 1")),
                "25P02",
                f"{label}: aborted_tx",
            )
            assert_command_ok(
                observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
                "ROLLBACK",
                f"{label}: rollback",
            )
            assert pq.transaction_status(conn_a) == PQTRANS_IDLE
            verify_b_lock_and_s0_bounds(pq, conn_b, bounds_table, label)
            verify_bounds_copy_out_recovery(
                pq,
                get_copy_fn,
                freemem_fn,
                conn_a,
                bounds_table,
                "simple",
                None,
                f"{label}: conn_a_reuse",
            )
            checkpoint("verify_idle", label, protocol, 2)
            records.append(
                {
                    "case_id": label,
                    "protocol": protocol,
                    "sqlstate": "54000",
                    "prefix_rows": expected_prefix_rows,
                }
            )

        # ------------------------------------------------------------------
        # Case 3: CleanBoundary blocked-send (`written == 0`) on Extended Query
        # explicit TX -> real PQcancel -> 57014 -> E -> 25P02 -> ROLLBACK -> reuse.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_clean_blocked_send_ext_pqcancel"
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", label
        )
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_a,
                    f"UPDATE public.{bounds_table} SET label = 'dirty_clean_send' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_write_block", "clean", 2, 0)
        start_copy_out(
            pq,
            conn_a,
            copy_bounds_query_text_sql,
            "extended",
            f"st36_clean_{proto_tag}",
            label,
        )
        for idx in range(2):
            rc, chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_a)
            assert rc > 0 and chunk.endswith(b"\n"), (label, idx, rc)
        checkpoint("confirm_write_blocked", label, protocol, pid_a, 0)
        issue_pq_cancel(pq, conn_a, label)

        tail_chunks, eof_rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_a)
        assert eof_rc == -1, (label, eof_rc)
        assert tail_chunks == [], (label, "must emit no blocked row after cancel", tail_chunks)
        results = drain_results(pq, conn_a)
        assert len(results) >= 1, (label, results)
        for r in results:
            assert r["status"] != PGRES_COMMAND_OK, (label, r)
            assert not r["command"].startswith("COPY"), (label, r)
        assert_fatal_error(
            results[-1], "57014", label, "canceling statement due to user request"
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR
        assert_fatal_error(
            observe(pq, pq.exec_simple(conn_a, "SELECT 1")),
            "25P02",
            f"{label}: aborted_tx",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{label}: rollback",
        )
        verify_b_lock_and_s0_bounds(pq, conn_b, bounds_table, label)
        verify_bounds_copy_out_recovery(
            pq,
            get_copy_fn,
            freemem_fn,
            conn_a,
            bounds_table,
            "extended",
            f"st36_clean_rec_{proto_tag}",
            f"{label}: conn_a_reuse",
        )
        assert_command_ok(
            observe(
                pq, pq.exec_simple(conn_a, f"DEALLOCATE st36_clean_{proto_tag}")
            ),
            "DEALLOCATE",
            f"{label}: dealloc1",
        )
        assert_command_ok(
            observe(
                pq, pq.exec_simple(conn_a, f"DEALLOCATE st36_clean_rec_{proto_tag}")
            ),
            "DEALLOCATE",
            f"{label}: dealloc2",
        )
        pq.finish(conn_a)
        conn_a = None
        checkpoint("verify_idle", label, protocol, 1)
        records.append({"case_id": label, "protocol": protocol, "sqlstate": "57014"})

        # ------------------------------------------------------------------
        # Case 4: PartialFrame half-frame blocked-send (`written == 11`) on
        # Simple Q Binary explicit TX -> PQcancel -> immediate close WITHOUT
        # appending 57014 or COPY n, rollback & lock release.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_partial_blocked_send_bin_pqcancel_close"
        conn_partial = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_partial = pq.backend_pid(conn_partial)
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_partial, "BEGIN")), "BEGIN", label
        )
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_partial,
                    f"UPDATE public.{bounds_table} SET label = 'dirty_partial_send' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_write_block", "partial", 2, 11)
        start_copy_out(
            pq, conn_partial, copy_bounds_table_bin_sql, "simple", None, label
        )
        for idx in range(2):
            rc, chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_partial)
            assert rc > 0, (label, idx, rc, len(chunk))
        checkpoint("confirm_write_blocked", label, protocol, pid_partial, 11)
        issue_pq_cancel(pq, conn_partial, label)

        _tail, _rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_partial)
        for r in drain_results(pq, conn_partial):
            assert r["status"] != PGRES_COMMAND_OK, (
                label,
                "half-frame cancel must NEVER report COPY n",
                r,
            )
            assert not r["command"].startswith("COPY"), (label, r)
            assert r["errors"].get("C") != "57014", (
                label,
                "half-frame close must NOT splice server ErrorResponse(57014)",
                r,
            )
        pq.finish(conn_partial)
        conn_partial = None
        checkpoint("verify_idle", label, protocol, 1)
        verify_b_lock_and_s0_bounds(pq, conn_b, bounds_table, label)
        verify_fresh_a2_recovery(
            pq,
            full_proto_fn,
            get_copy_fn,
            freemem_fn,
            port,
            database,
            bounds_table,
            protocol,
            "simple",
            None,
            f"{label}: a2_recovery",
        )
        checkpoint("verify_idle", f"{label}_after_a2", protocol, 1)
        records.append(
            {"case_id": label, "protocol": protocol, "half_frame_closed": True}
        )

        # ------------------------------------------------------------------
        # Case 5: Real OS kernel blocked-send (SO_SNDBUF=16KiB, SO_RCVBUF=16KiB,
        # NO synthetic pause hook) + peer EOF (`SHUT_RDWR`) in explicit TX.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_os_blocked_send_peer_eof"
        checkpoint("tune_sndbuf", TUNED_BUF_BYTES)
        conn_eof = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_eof = pq.backend_pid(conn_eof)
        eof_fd = int(pq_socket_fn(conn_eof))
        assert eof_fd >= 0
        tune_socket_rcvbuf(libc_setsockopt, eof_fd, TUNED_BUF_BYTES)
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_eof, "BEGIN")), "BEGIN", label
        )
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_eof,
                    f"UPDATE public.{large_table} SET v = 3655 WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        start_copy_out(
            pq, conn_eof, copy_large_query_text_sql, "simple", None, label
        )
        for idx in range(2):
            rc, chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_eof)
            assert rc > 0 and chunk.endswith(b"\n"), (label, idx, rc)
        checkpoint("confirm_os_blocked", label, protocol, pid_eof, 50)
        assert int(libc_shutdown(eof_fd, pysocket.SHUT_RDWR)) == 0
        _tail, _rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_eof)
        for r in drain_results(pq, conn_eof):
            assert r["status"] != PGRES_COMMAND_OK, (
                label,
                "peer EOF must NEVER report COPY n",
                r,
            )
            assert not r["command"].startswith("COPY"), (label, r)
        pq.finish(conn_eof)
        conn_eof = None
        checkpoint("tune_sndbuf", 0)
        checkpoint("verify_idle", label, protocol, 1)
        verify_b_lock_and_s0_large(pq, conn_b, large_table, label)
        records.append(
            {"case_id": label, "protocol": protocol, "disconnect": "SHUT_RDWR"}
        )

        # ------------------------------------------------------------------
        # Case 6: Dedicated server shutdown during real OS kernel blocked-send.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_os_blocked_send_server_shutdown"
        conn_sh = connect_libpq(
            pq, full_proto_fn, shutdown_port, database, protocol
        )
        pid_sh = pq.backend_pid(conn_sh)
        sh_fd = int(pq_socket_fn(conn_sh))
        assert sh_fd >= 0
        tune_socket_rcvbuf(libc_setsockopt, sh_fd, TUNED_BUF_BYTES)
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_sh, "BEGIN")), "BEGIN", label
        )
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_sh,
                    f"UPDATE public.{large_table} SET v = 3666 WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        start_copy_out(
            pq, conn_sh, copy_large_query_text_sql, "simple", None, label
        )
        for idx in range(2):
            rc, chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_sh)
            assert rc > 0 and chunk.endswith(b"\n"), (label, idx, rc)
        checkpoint("trigger_shutdown_os_blocked", label, protocol, pid_sh, 50)
        _tail, _rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_sh)
        for r in drain_results(pq, conn_sh):
            assert r["status"] != PGRES_COMMAND_OK, (
                label,
                "shutdown must NEVER report COPY n",
                r,
            )
            assert not r["command"].startswith("COPY"), (label, r)
        pq.finish(conn_sh)
        conn_sh = None
        verify_b_lock_and_s0_large(pq, conn_b, large_table, label)
        verify_fresh_a2_recovery(
            pq,
            full_proto_fn,
            get_copy_fn,
            freemem_fn,
            port,
            database,
            bounds_table,
            protocol,
            "extended",
            f"st36_sh_a2_{proto_tag}",
            f"{label}: a2_recovery",
        )
        checkpoint("verify_idle", f"{label}_after_a2", protocol, 1)
        records.append({"case_id": label, "protocol": protocol, "shutdown": True})
    finally:
        for conn in (conn_sh, conn_eof, conn_partial, conn_a, conn_slow, conn_b):
            if conn is not None:
                if pq.transaction_status(conn) in (PQTRANS_INTRANS, PQTRANS_INERROR):
                    try:
                        res = pq.exec_simple(conn, "ROLLBACK")
                        if res:
                            pq.PQclear(res)
                    except Exception:
                        pass
                pq.finish(conn)

    checkpoint("after_proto_close", protocol)
    return records


def main() -> int:
    if hasattr(signal, "SIGPIPE"):
        signal.signal(signal.SIGPIPE, signal.SIG_IGN)
    if len(sys.argv) != 11:
        raise SystemExit(
            "usage: pg_lifecycle_36.py <pg_port> <sh30_port> <sh32_port> <db> "
            "<large_table> <bounds_table> <expected_text_sha256> "
            "<expected_csv_sha256> <oversized_row_limit> <cum_output_limit>"
        )
    port = int(sys.argv[1])
    shutdown_ports = {
        "3.0": int(sys.argv[2]),
        "3.2": int(sys.argv[3]),
    }
    database = sys.argv[4]
    large_table = sys.argv[5]
    bounds_table = sys.argv[6]
    expected_text_sha256 = sys.argv[7]
    expected_csv_sha256 = sys.argv[8]
    oversized_row_limit = int(sys.argv[9])
    cum_output_limit = int(sys.argv[10])

    pq = LibpqClient(resolve_libpq_library())
    libpq_version = pq.lib_version()
    assert libpq_version >= 180000, f"libpq 18+ required, got {libpq_version}"

    full_proto_fn = getattr(pq._lib, "PQfullProtocolVersion")
    full_proto_fn.restype = c.c_int
    full_proto_fn.argtypes = [c.c_void_p]

    get_copy_fn = getattr(pq._lib, "PQgetCopyData")
    get_copy_fn.restype = c.c_int
    get_copy_fn.argtypes = [c.c_void_p, c.POINTER(c.c_void_p), c.c_int]

    freemem_fn = getattr(pq._lib, "PQfreemem")
    freemem_fn.restype = None
    freemem_fn.argtypes = [c.c_void_p]

    pq_socket_fn = getattr(pq._lib, "PQsocket")
    pq_socket_fn.restype = c.c_int
    pq_socket_fn.argtypes = [c.c_void_p]

    libc = resolve_libc()
    libc_shutdown = getattr(libc, "shutdown")
    libc_shutdown.restype = c.c_int
    libc_shutdown.argtypes = [c.c_int, c.c_int]

    libc_setsockopt = getattr(libc, "setsockopt")
    libc_setsockopt.restype = c.c_int
    libc_setsockopt.argtypes = [c.c_int, c.c_int, c.c_int, c.c_void_p, c.c_uint]

    all_records: list[dict[str, Any]] = []
    for protocol in ("3.0", "3.2"):
        all_records.extend(
            run_protocol_suite(
                pq,
                full_proto_fn,
                get_copy_fn,
                freemem_fn,
                pq_socket_fn,
                libc_shutdown,
                libc_setsockopt,
                port,
                shutdown_ports[protocol],
                database,
                large_table,
                bounds_table,
                expected_text_sha256,
                expected_csv_sha256,
                oversized_row_limit,
                cum_output_limit,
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
    print(f"PG_LIFECYCLE_36_SUMMARY {json.dumps(summary)}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
