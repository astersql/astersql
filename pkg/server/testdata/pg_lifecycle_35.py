# Copyright 2026 AsterSQL.
"""Task 35 (pg_lifecycle_35): Real libpq 18 COPY-OUT READ/ENCODE interrupt probe.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections using PQexec /
PQprepare / PQexecPrepared / PQgetCopyData / PQfreemem / PQgetResult /
PQgetCancel / PQcancel / PQfreeCancel / PQsocket against AsterSQL's active
COPY OUT READ and ENCODE barriers after `CopyOutResponse` (`H`), coordinating
deterministic server-side barrier and resource-reclaim checks via stdout/stdin
checkpoints:
  1. Baseline valid COPY OUT (Simple Text, Extended CSV HEADER, Extended Binary)
     verifying exact 5-row contents, NULLs, empty strings, escapes, UTF-8,
     CSV header/quoting, Binary PGCOPY header + tuples + `-1` trailer, and
     `COPY 5`; cross-checked on observer B (values + int4/text metadata) and
     MySQL observer.
  2. Simple Q explicit TX (`BEGIN` + `UPDATE id=1` holding pessimistic row lock
     + Table Text COPY OUT with `max_batch_rows=2`) paused at multi-batch READ
     barrier (`CopyOutScanBarrier` after batch 1 = 2 rows emitted):
     - Client receives `H` + 2 real `d` rows via `PQgetCopyData`, Rust confirms
       open table snapshot guard == 1, then client issues real `PQcancel`.
     - Main connection receives `PGRES_FATAL_ERROR` with SQLSTATE `57014` and
       NEVER receives `PGRES_COMMAND_OK` / `COPY n` or rows 3..5.
     - Transaction enters `PQTRANS_INERROR` ('E'), follow-up `SELECT 1` fails
       with `25P02`, `ROLLBACK` restores `PQTRANS_IDLE` ('I').
     - Observer B proves `S0` intact and immediately acquires & rolls back the
       row-1 write lock; conn A & fresh A2 complete healthy Q & Extended COPY OUT.
  3. Extended Query (`PQprepare` + `PQexecPrepared`) explicit TX (`BEGIN` +
     `UPDATE id=1` + Query CSV HEADER COPY OUT) paused at ENCODE barrier
     (`CopyOutBarrierPoint::DuringRowEncode { after_rows: 1 }`):
     - Client receives `H` + CSV header + row 1 via `PQgetCopyData`; Rust
       confirms open query guard == 1 AND live encoding cache
       (`active_buffered_bytes > 0`, `active_in_flight_bytes > 0`).
     - Real `PQcancel` yields `57014` with NO row 2..5 and NO `COPY n`,
       `E` -> `25P02` -> `ROLLBACK` -> B lock probe + `S0` + A2 recovery.
  4. Simple Q explicit TX (`BEGIN` + `UPDATE id=1` + Table Binary COPY OUT)
     paused at ENCODE barrier (`DuringRowEncode { after_rows: 1 }`):
     - Client receives `H` + row 1 binary `d` chunk (with 19-byte PGCOPY header),
       Rust confirms open table guard == 1 and live `active_in_flight_bytes > 0`,
       then client disconnects via `shutdown(PQsocket(conn), SHUT_RDWR)`
       WITHOUT any manual barrier release.
     - Never reports `PGRES_COMMAND_OK` / `COPY n`, server wakes automatically
       via `is_peer_alive()`, reclaims snapshot/encoding cache/worker/socket/
       context/ID to baseline, rolls back row-1 update & releases lock (B lock
       probe + `S0` + MySQL), and fresh A2 completes healthy COPY OUT.
  5. Dedicated shutdown server (`server.close()`) during real libpq 18 Table
     Text COPY OUT ENCODE barrier (`DuringRowEncode { after_rows: 1 }` in
     explicit TX `BEGIN` + `UPDATE id=1`):
     - Server shuts down promptly to all-zero resources & refuses new
       connections; client never observes `PGRES_COMMAND_OK` / `COPY n`;
       observer B proves `S0` and immediate row-1 lock acquisition; fresh A2
       on main server completes healthy COPY OUT.

Usage:
    python3 -E pg_lifecycle_35.py <pg_port> <shutdown_pg_port_30> <shutdown_pg_port_32> <database> <table>
"""
from __future__ import annotations

import ctypes as c
import ctypes.util
import json
import os
from pathlib import Path
import signal
import socket as pysocket
import struct
import sys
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

PGCOPY_SIGNATURE = b"PGCOPY\n\xff\r\n\x00"
PGCOPY_HEADER = PGCOPY_SIGNATURE + struct.pack("!ii", 0, 0)
PGCOPY_TRAILER = struct.pack("!h", -1)

S0_ROWS: list[list[str | None]] = [
    ["1", "base_1", "init"],
    ["2", None, ""],
    ["3", "é_utf8", None],
    ["4", "tab\there\nline", 'quote"and,comma'],
    ["5", "\\N", "last_row"],
]

EXPECTED_TEXT_ROWS: list[bytes] = [
    b"1\tbase_1\tinit\n",
    b"2\t\\N\t\n",
    "3\té_utf8\t\\N\n".encode("utf-8"),
    b"4\ttab\\there\\nline\tquote\"and,comma\n",
    b"5\t\\\\N\tlast_row\n",
]

EXPECTED_CSV_HEADER = b"id,v,note\n"
EXPECTED_CSV_ROWS: list[bytes] = [
    b"1,base_1,init\n",
    b'2,,""\n',
    "3,é_utf8,\n".encode("utf-8"),
    b'4,"tab\there\nline","quote""and,comma"\n',
    b"5,\\N,last_row\n",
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
    parts = ["PG_LIFECYCLE_35_CP", name] + [str(arg) for arg in args]
    print(" ".join(parts), flush=True)
    line = sys.stdin.readline()
    assert line.strip() == "continue", (
        f"unexpected checkpoint reply for {name}: {line!r}"
    )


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


def fetch_table_rows(
    pq: LibpqClient,
    conn: Any,
    table: str,
    label: str,
) -> list[list[str | None]]:
    obs = observe(
        pq,
        pq.exec_simple(conn, f"SELECT id, v, note FROM public.{table} ORDER BY id"),
    )
    assert obs["status"] == PGRES_TUPLES_OK, (label, obs)
    fields = obs["fields"]
    assert [f["name"] for f in fields] == ["id", "v", "note"], (label, fields)
    assert fields[0]["oid"] == OID_INT4 and fields[0]["size"] == 4, (label, fields[0])
    assert fields[1]["oid"] == OID_TEXT and fields[1]["size"] == -1, (label, fields[1])
    assert fields[2]["oid"] == OID_TEXT and fields[2]["size"] == -1, (label, fields[2])
    return obs["rows_text"]


def build_expected_binary_payload(
    rows: list[list[str | None]],
) -> bytes:
    out = bytearray(PGCOPY_HEADER)
    for row in rows:
        out.extend(struct.pack("!h", 3))
        row_id = int(row[0])  # type: ignore[arg-type]
        out.extend(struct.pack("!ii", 4, row_id))
        for cell in (row[1], row[2]):
            if cell is None:
                out.extend(struct.pack("!i", -1))
            else:
                raw = cell.encode("utf-8")
                out.extend(struct.pack("!i", len(raw)))
                out.extend(raw)
    out.extend(PGCOPY_TRAILER)
    return bytes(out)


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
) -> tuple[list[bytes], int]:
    chunks: list[bytes] = []
    while True:
        rc, chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn)
        if rc > 0:
            chunks.append(chunk)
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


def verify_b_lock_and_s0(
    pq: LibpqClient,
    conn_b: Any,
    table: str,
    label: str,
) -> None:
    assert fetch_table_rows(pq, conn_b, table, f"{label}: b_s0_before_lock") == S0_ROWS
    assert_command_ok(
        observe(pq, pq.exec_simple(conn_b, "BEGIN")), "BEGIN", f"{label}: b_begin"
    )
    assert_command_ok(
        observe(
            pq,
            pq.exec_simple(
                conn_b,
                f"UPDATE public.{table} SET v = 'lock_probe_ok' WHERE id = 1",
            ),
        ),
        "UPDATE 1",
        f"{label}: b_lock_probe_update",
    )
    assert_command_ok(
        observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
        "ROLLBACK",
        f"{label}: b_lock_probe_rollback",
    )
    assert pq.transaction_status(conn_b) == PQTRANS_IDLE
    assert fetch_table_rows(pq, conn_b, table, f"{label}: b_s0_after_lock") == S0_ROWS


def verify_copy_out_recovery_on_conn(
    pq: LibpqClient,
    get_copy_fn: Any,
    freemem_fn: Any,
    conn: Any,
    sql: str,
    mode: str,
    stmt_name: str | None,
    label: str,
) -> None:
    start_copy_out(pq, conn, sql, mode, stmt_name, f"{label}: open")
    chunks, eof_rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn)
    assert eof_rc == -1, (label, eof_rc)
    assert chunks == EXPECTED_TEXT_ROWS, (label, chunks)
    results = drain_results(pq, conn)
    assert len(results) == 1, (label, results)
    assert_command_ok(results[0], "COPY 5", f"{label}: complete")
    assert pq.transaction_status(conn) == PQTRANS_IDLE


def verify_fresh_a2_copy_out_recovery(
    pq: LibpqClient,
    full_proto_fn: Any,
    get_copy_fn: Any,
    freemem_fn: Any,
    port: int,
    database: str,
    table: str,
    protocol: str,
    mode: str,
    stmt_suffix: str,
    label: str,
) -> None:
    sql = (
        f"COPY (SELECT id, v, note FROM public.{table} ORDER BY id) "
        f"TO STDOUT WITH (FORMAT text)"
    )
    conn_a2 = connect_libpq(pq, full_proto_fn, port, database, protocol)
    try:
        stmt_name = f"st35_a2_{stmt_suffix}" if mode == "extended" else None
        verify_copy_out_recovery_on_conn(
            pq, get_copy_fn, freemem_fn, conn_a2, sql, mode, stmt_name, label
        )
    finally:
        pq.finish(conn_a2)


def verify_explicit_tx_cancel_recovery(
    pq: LibpqClient,
    get_copy_fn: Any,
    freemem_fn: Any,
    conn_a: Any,
    conn_b: Any,
    table: str,
    mode: str,
    stmt_suffix: str,
    label: str,
) -> None:
    assert pq.transaction_status(conn_a) == PQTRANS_INERROR, (
        f"{label}: expected PQTRANS_INERROR after COPY OUT cancel"
    )
    err_25p02 = observe(pq, pq.exec_simple(conn_a, "SELECT 1"))
    assert_fatal_error(err_25p02, "25P02", f"{label}: aborted_tx_probe")
    assert pq.transaction_status(conn_a) == PQTRANS_INERROR

    rb = observe(pq, pq.exec_simple(conn_a, "ROLLBACK"))
    assert_command_ok(rb, "ROLLBACK", f"{label}: rollback")
    assert pq.transaction_status(conn_a) == PQTRANS_IDLE
    assert fetch_table_rows(pq, conn_a, table, f"{label}: conn_a_s0") == S0_ROWS
    verify_b_lock_and_s0(pq, conn_b, table, label)

    rec_sql = (
        f"COPY (SELECT id, v, note FROM public.{table} ORDER BY id) "
        f"TO STDOUT WITH (FORMAT text)"
    )
    stmt_name = f"st35_rec_{stmt_suffix}" if mode == "extended" else None
    verify_copy_out_recovery_on_conn(
        pq,
        get_copy_fn,
        freemem_fn,
        conn_a,
        rec_sql,
        mode,
        stmt_name,
        f"{label}: conn_a_recovery",
    )


def run_protocol_suite(
    pq: LibpqClient,
    full_proto_fn: Any,
    get_copy_fn: Any,
    freemem_fn: Any,
    pq_socket_fn: Any,
    libc_shutdown: Any,
    port: int,
    shutdown_port: int,
    database: str,
    table: str,
    protocol: str,
) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    proto_tag = protocol.replace(".", "_")
    copy_table_text_sql = (
        f"COPY public.{table} (id, v, note) TO STDOUT WITH (FORMAT text)"
    )
    copy_table_bin_sql = (
        f"COPY public.{table} (id, v, note) TO STDOUT WITH (FORMAT binary)"
    )
    copy_query_csv_hdr_sql = (
        f"COPY (SELECT id, v, note FROM public.{table} ORDER BY id) "
        f"TO STDOUT WITH (FORMAT csv, HEADER true)"
    )
    copy_query_bin_sql = (
        f"COPY (SELECT id, v, note FROM public.{table} ORDER BY id) "
        f"TO STDOUT WITH (FORMAT binary)"
    )
    expected_bin_payload = build_expected_binary_payload(S0_ROWS)

    conn_a = None
    conn_b = None
    conn_eof = None
    conn_sh = None
    try:
        conn_a = connect_libpq(pq, full_proto_fn, port, database, protocol)
        conn_b = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_a = pq.backend_pid(conn_a)
        pid_b = pq.backend_pid(conn_b)
        assert pid_a > 0 and pid_b > 0 and pid_a != pid_b
        assert fetch_table_rows(pq, conn_b, table, f"{protocol}/init_s0") == S0_ROWS

        # ------------------------------------------------------------------
        # Case 1: Baseline valid Text / CSV HEADER / Binary COPY OUT control.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_baseline_valid_copy_out"
        start_copy_out(
            pq, conn_a, copy_table_text_sql, "simple", None, f"{label}_text"
        )
        txt_chunks, eof_rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_a)
        assert eof_rc == -1, (f"{label}_text", eof_rc)
        assert sorted(txt_chunks) == sorted(EXPECTED_TEXT_ROWS), (
            f"{label}_text",
            txt_chunks,
        )
        res = drain_results(pq, conn_a)
        assert len(res) == 1
        assert_command_ok(res[0], "COPY 5", f"{label}_text")

        start_copy_out(
            pq,
            conn_a,
            copy_query_csv_hdr_sql,
            "extended",
            f"st35_base_csv_{proto_tag}",
            f"{label}_csv",
        )
        csv_chunks, eof_rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_a)
        assert eof_rc == -1, (f"{label}_csv", eof_rc)
        assert csv_chunks == [EXPECTED_CSV_HEADER] + EXPECTED_CSV_ROWS, (
            f"{label}_csv",
            csv_chunks,
        )
        res = drain_results(pq, conn_a)
        assert len(res) == 1
        assert_command_ok(res[0], "COPY 5", f"{label}_csv")

        start_copy_out(
            pq,
            conn_a,
            copy_query_bin_sql,
            "extended",
            f"st35_base_bin_{proto_tag}",
            f"{label}_bin",
        )
        bin_chunks, eof_rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_a)
        assert eof_rc == -1, (f"{label}_bin", eof_rc)
        assert b"".join(bin_chunks) == expected_bin_payload, (
            f"{label}_bin",
            len(b"".join(bin_chunks)),
            len(expected_bin_payload),
        )
        assert bin_chunks[-1] == PGCOPY_TRAILER, (f"{label}_bin", bin_chunks[-1])
        res = drain_results(pq, conn_a)
        assert len(res) == 1
        assert_command_ok(res[0], "COPY 5", f"{label}_bin")

        checkpoint("verify_idle", label, protocol, 2)
        records.append(
            {
                "case_id": label,
                "protocol": protocol,
                "formats": ["text", "csv_header", "binary"],
            }
        )

        # ------------------------------------------------------------------
        # Case 2: Simple Q explicit TX + Table Text COPY OUT READ barrier
        # (`CopyOutScanBarrier` after batch 1 = 2 rows) -> real PQcancel.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_simple_tx_read_barrier_pqcancel"
        assert_command_ok(observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", label)
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_a,
                    f"UPDATE public.{table} SET v = 'dirty_read_cancel' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_scan_barrier", 1, protocol)
        start_copy_out(pq, conn_a, copy_table_text_sql, "simple", None, label)
        read_chunks: list[bytes] = []
        for idx in range(2):
            rc, chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_a)
            assert rc > 0, (label, f"expected row #{idx + 1}", rc)
            read_chunks.append(chunk)
        checkpoint("confirm_paused", label, protocol, pid_a, "table", 2, 0)

        assert fetch_table_rows(pq, conn_b, table, f"{label}: b_s0_during_read") == S0_ROWS
        issue_pq_cancel(pq, conn_a, label)

        tail_chunks, eof_rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_a)
        assert eof_rc == -1, (label, eof_rc)
        assert tail_chunks == [], (label, "must emit no extra rows after cancel", tail_chunks)
        results = drain_results(pq, conn_a)
        assert len(results) >= 1, (label, "expected final PGresult")
        for r in results:
            assert r["status"] != PGRES_COMMAND_OK, (label, "must never report COPY n", r)
            assert not r["command"].startswith("COPY"), (label, r)
        assert_fatal_error(
            results[-1], "57014", label, "canceling statement due to user request"
        )

        verify_explicit_tx_cancel_recovery(
            pq, get_copy_fn, freemem_fn, conn_a, conn_b, table, "simple", f"r_{proto_tag}", label
        )
        checkpoint("verify_idle", label, protocol, 2)
        verify_fresh_a2_copy_out_recovery(
            pq,
            full_proto_fn,
            get_copy_fn,
            freemem_fn,
            port,
            database,
            table,
            protocol,
            "simple",
            f"r_{proto_tag}",
            f"{label}_a2",
        )
        checkpoint("verify_idle", f"{label}_after_a2", protocol, 2)
        records.append({"case_id": label, "protocol": protocol, "sqlstate": "57014"})

        # ------------------------------------------------------------------
        # Case 3: Extended Query explicit TX + Query CSV HEADER COPY OUT
        # ENCODE barrier (`DuringRowEncode { after_rows: 1 }`) -> real PQcancel.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_extended_tx_encode_barrier_pqcancel"
        assert_command_ok(observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", label)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_a,
                    f"UPDATE public.{table} SET v = 'dirty_encode_cancel' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_encode_barrier", "query", 1, protocol)
        start_copy_out(
            pq,
            conn_a,
            copy_query_csv_hdr_sql,
            "extended",
            f"st35_ext_enc_cancel_{proto_tag}",
            label,
        )
        rc_hdr, hdr_chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_a)
        assert rc_hdr > 0 and hdr_chunk == EXPECTED_CSV_HEADER, (label, rc_hdr, hdr_chunk)
        rc_r1, r1_chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_a)
        assert rc_r1 > 0 and r1_chunk == b"1,dirty_encode_cancel,init\n", (
            label,
            rc_r1,
            r1_chunk,
        )
        checkpoint("confirm_paused", label, protocol, pid_a, "query", 1, 1)

        assert fetch_table_rows(pq, conn_b, table, f"{label}: b_s0_during_encode") == S0_ROWS
        issue_pq_cancel(pq, conn_a, label)

        tail_chunks, eof_rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_a)
        assert eof_rc == -1, (label, eof_rc)
        assert tail_chunks == [], (label, "must emit no row 2+ after encode cancel", tail_chunks)
        results = drain_results(pq, conn_a)
        assert len(results) >= 1, (label, "expected final PGresult")
        for r in results:
            assert r["status"] != PGRES_COMMAND_OK, (label, "must never report COPY n", r)
            assert not r["command"].startswith("COPY"), (label, r)
        assert_fatal_error(
            results[-1], "57014", label, "canceling statement due to user request"
        )

        verify_explicit_tx_cancel_recovery(
            pq,
            get_copy_fn,
            freemem_fn,
            conn_a,
            conn_b,
            table,
            "extended",
            f"e_{proto_tag}",
            label,
        )
        checkpoint("verify_idle", label, protocol, 2)
        verify_fresh_a2_copy_out_recovery(
            pq,
            full_proto_fn,
            get_copy_fn,
            freemem_fn,
            port,
            database,
            table,
            protocol,
            "extended",
            f"e_{proto_tag}",
            f"{label}_a2",
        )
        checkpoint("verify_idle", f"{label}_after_a2", protocol, 2)
        records.append({"case_id": label, "protocol": protocol, "sqlstate": "57014"})

        # ------------------------------------------------------------------
        # Case 4: Simple Q explicit TX + Table Binary COPY OUT ENCODE barrier
        # (`DuringRowEncode { after_rows: 1 }`) -> peer EOF (`SHUT_RDWR`),
        # WITHOUT any manual barrier release.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_simple_tx_encode_barrier_eof"
        conn_eof = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_eof = pq.backend_pid(conn_eof)
        assert pid_eof > 0 and pid_eof not in (pid_a, pid_b)
        assert_command_ok(observe(pq, pq.exec_simple(conn_eof, "BEGIN")), "BEGIN", label)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_eof,
                    f"UPDATE public.{table} SET v = 'dirty_encode_eof' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_encode_barrier", "table", 1, protocol)
        start_copy_out(pq, conn_eof, copy_table_bin_sql, "simple", None, label)
        rc_b1, b1_chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_eof)
        assert rc_b1 > 0 and b1_chunk.startswith(PGCOPY_HEADER), (label, rc_b1, b1_chunk[:24])
        checkpoint("confirm_paused", label, protocol, pid_eof, "table", 1, 1)

        assert fetch_table_rows(pq, conn_b, table, f"{label}: b_s0_during_eof") == S0_ROWS
        eof_fd = int(pq_socket_fn(conn_eof))
        assert eof_fd >= 0
        assert int(libc_shutdown(eof_fd, pysocket.SHUT_RDWR)) == 0
        _tail, _rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_eof)
        for r in drain_results(pq, conn_eof):
            assert r["status"] != PGRES_COMMAND_OK, (label, "EOF must never report COPY n", r)
            assert not r["command"].startswith("COPY"), (label, r)
        pq.finish(conn_eof)
        conn_eof = None

        checkpoint("verify_idle", label, protocol, 2)
        verify_b_lock_and_s0(pq, conn_b, table, label)
        verify_fresh_a2_copy_out_recovery(
            pq,
            full_proto_fn,
            get_copy_fn,
            freemem_fn,
            port,
            database,
            table,
            protocol,
            "simple",
            f"d_{proto_tag}",
            f"{label}_a2",
        )
        checkpoint("verify_idle", f"{label}_after_a2", protocol, 2)
        records.append({"case_id": label, "protocol": protocol, "disconnect": "SHUT_RDWR"})

        # ------------------------------------------------------------------
        # Case 5: Dedicated shutdown server during active COPY-OUT ENCODE.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_encode_barrier_server_shutdown"
        conn_sh = connect_libpq(pq, full_proto_fn, shutdown_port, database, protocol)
        pid_sh = pq.backend_pid(conn_sh)
        assert pid_sh > 0
        assert_command_ok(observe(pq, pq.exec_simple(conn_sh, "BEGIN")), "BEGIN", label)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_sh,
                    f"UPDATE public.{table} SET v = 'dirty_encode_shutdown' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_encode_barrier", "table", 1, protocol)
        start_copy_out(pq, conn_sh, copy_table_text_sql, "simple", None, label)
        rc_s1, s1_chunk = get_copy_chunk(get_copy_fn, freemem_fn, conn_sh)
        assert rc_s1 > 0 and s1_chunk.endswith(b"\n"), (label, rc_s1, s1_chunk)

        checkpoint("trigger_shutdown", label, protocol, pid_sh, 1)

        _tail, _rc = drain_copy_chunks(get_copy_fn, freemem_fn, conn_sh)
        for r in drain_results(pq, conn_sh):
            assert r["status"] != PGRES_COMMAND_OK, (
                label,
                "shutdown must never report COPY n",
                r,
            )
            assert not r["command"].startswith("COPY"), (label, r)
        pq.finish(conn_sh)
        conn_sh = None

        verify_b_lock_and_s0(pq, conn_b, table, label)
        verify_fresh_a2_copy_out_recovery(
            pq,
            full_proto_fn,
            get_copy_fn,
            freemem_fn,
            port,
            database,
            table,
            protocol,
            "extended",
            f"sh_{proto_tag}",
            f"{label}_a2",
        )
        checkpoint("verify_idle", f"{label}_after_a2", protocol, 2)
        records.append({"case_id": label, "protocol": protocol, "shutdown": True})
    finally:
        for conn in (conn_sh, conn_eof, conn_a, conn_b):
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
    if len(sys.argv) != 6:
        raise SystemExit(
            "usage: pg_lifecycle_35.py <pg_port> <shutdown_pg_port_30> <shutdown_pg_port_32> <database> <table>"
        )
    port = int(sys.argv[1])
    shutdown_ports = {
        "3.0": int(sys.argv[2]),
        "3.2": int(sys.argv[3]),
    }
    database = sys.argv[4]
    table = sys.argv[5]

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
                port,
                shutdown_ports[protocol],
                database,
                table,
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
    print(f"PG_LIFECYCLE_35_SUMMARY {json.dumps(summary)}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
