# Copyright 2026 AsterSQL.
"""Task 34 (pg_lifecycle_34): Real libpq 18 COPY-IN BLOCK cancel/EOF/shutdown probe.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections using PQputCopyData /
PQputCopyEnd / PQexec / PQprepare / PQexecPrepared / PQgetResult / PQgetCancel /
PQcancel / PQfreeCancel / PQsocket against AsterSQL's active COPY IN wait state
(`G` received, >= 1 valid staged row plus live partial decoder cache, blocked
waiting for the next `d` frame), coordinating deterministic server-side wait
observers and resource-reclaim checks via stdout/stdin checkpoints:
  1. Baseline valid COPY IN (Simple Text, Extended CSV, Extended Binary) with
     NULLs, empty strings, and UTF-8 text; verified on observer B (values +
     int4/text metadata) and MySQL observer, then restored to S0.
  2. Simple Q explicit TX (`BEGIN` + `UPDATE id=1` holding pessimistic row lock
     + Text COPY IN -> `G` -> staged row + partial decoder cache -> waiting for
     next `d`) cancelled via real libpq `PQgetCancel` + `PQcancel` over an
     independent TCP socket:
     - Main connection receives `PGRES_FATAL_ERROR` with SQLSTATE `57014` and
       NEVER receives `PGRES_COMMAND_OK` / `COPY n`.
     - Transaction enters `PQTRANS_INERROR` ('E'), follow-up `SELECT 1` fails
       with `25P02`, `ROLLBACK` restores `PQTRANS_IDLE` ('I').
     - Observer B proves zero partial writes (S0) and immediately acquires &
       rolls back the row-1 write lock; fresh libpq connection A2 completes a
       healthy COPY IN (`COPY 1`) verified by B & MySQL.
  3. Extended Query (`PQprepare` + `PQexecPrepared`) explicit TX (`BEGIN` +
     `UPDATE id=1` + CSV COPY IN -> `G` -> staged row + quoted partial decoder
     cache -> waiting for next `d`) cancelled via real libpq `PQcancel`:
     - Same `57014` / no `COPY n` / `E` / `25P02` / `ROLLBACK` / B lock probe /
       S0 / A2 recovery COPY IN contract.
  4. Simple Q explicit TX (`BEGIN` + `UPDATE id=1` + Text COPY IN -> `G` ->
     staged row + partial decoder cache -> waiting for next `d`) interrupted by
     peer EOF (`shutdown(PQsocket(conn), SHUT_RDWR)` without `CopyDone` or
     `Terminate`):
     - Never reports `PGRES_COMMAND_OK` / `COPY n`, server reclaims worker,
       socket, context, connection ID, and COPY IN decoder/staged accounting to
       baseline, rolls back uncommitted writes & releases row-1 lock (verified
       by B lock probe + S0 + MySQL), and fresh A2 completes a healthy COPY IN.
  5. Dedicated shutdown server (`server.close()`) during real libpq 18 COPY-IN
     BLOCK (`BEGIN` + `UPDATE id=1` + Text COPY IN -> `G` -> staged row +
     partial decoder cache -> waiting for next `d`):
     - Server shuts down promptly to all-zero resources & refuses new
       connections; client never observes `PGRES_COMMAND_OK` / `COPY n`;
       observer B proves S0 and immediate row-1 lock acquisition; fresh A2 on
       main server completes a healthy COPY IN.

Usage:
    python3 -E pg_lifecycle_34.py <pg_port> <shutdown_pg_port_30> <shutdown_pg_port_32> <database> <table>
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

PGRES_COPY_IN = 4
OID_INT4 = 23
OID_TEXT = 25

PGCOPY_SIGNATURE = b"PGCOPY\n\xff\r\n\x00"
PGCOPY_HEADER = PGCOPY_SIGNATURE + struct.pack("!ii", 0, 0)
PGCOPY_TRAILER = struct.pack("!h", -1)

S0_ROWS: list[list[str | None]] = [
    ["1", "base_1", "init"],
    ["2", None, ""],
    ["3", "é_utf8", None],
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
    parts = ["PG_LIFECYCLE_34_CP", name] + [str(arg) for arg in args]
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


def build_binary_copy_payload(
    rows: list[tuple[int, str | None, str | None]],
) -> bytes:
    out = bytearray(PGCOPY_HEADER)
    for row_id, v, note in rows:
        out.extend(struct.pack("!h", 3))
        out.extend(struct.pack("!ii", 4, row_id))
        for cell in (v, note):
            if cell is None:
                out.extend(struct.pack("!i", -1))
            else:
                raw = cell.encode("utf-8")
                out.extend(struct.pack("!i", len(raw)))
                out.extend(raw)
    out.extend(PGCOPY_TRAILER)
    return bytes(out)


def put_copy_data(put_fn: Any, conn: Any, chunk: bytes) -> int:
    if not chunk:
        return int(put_fn(conn, None, 0))
    buf = c.create_string_buffer(chunk, len(chunk))
    return int(put_fn(conn, c.addressof(buf), len(chunk)))


def drain_results(pq: LibpqClient, conn: Any) -> list[dict[str, Any]]:
    results: list[dict[str, Any]] = []
    while True:
        res = pq.PQgetResult(conn)
        if not res:
            break
        results.append(observe(pq, res))
    return results


def start_copy_in(
    pq: LibpqClient,
    conn: Any,
    sql: str,
    mode: str,
    stmt_name: str | None,
    label: str,
) -> None:
    if mode == "simple":
        init = observe(pq, pq.exec_simple(conn, sql))
    elif mode == "extended":
        assert stmt_name is not None
        prep = observe(
            pq,
            pq.PQprepare(conn, stmt_name.encode("utf-8"), sql.encode("utf-8"), 0, None),
        )
        assert_command_ok(prep, "", f"{label}: prepare")
        init = observe(
            pq,
            pq.PQexecPrepared(conn, stmt_name.encode("utf-8"), 0, None, None, None, 0),
        )
    else:
        raise ValueError(f"unsupported mode: {mode}")
    assert init["status"] == PGRES_COPY_IN, (label, init)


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
    assert_command_ok(observe(pq, pq.exec_simple(conn_b, "BEGIN")), "BEGIN", f"{label}: b_begin")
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


def verify_fresh_a2_copy_recovery(
    pq: LibpqClient,
    full_proto_fn: Any,
    put_data_fn: Any,
    put_end_fn: Any,
    port: int,
    database: str,
    table: str,
    protocol: str,
    conn_b: Any,
    row_id: int,
    mode: str,
    label: str,
) -> None:
    copy_sql = f"COPY public.{table} (id, v, note) FROM STDIN WITH (FORMAT text)"
    conn_a2 = connect_libpq(pq, full_proto_fn, port, database, protocol)
    try:
        stmt_name = f"st34_a2_{row_id}" if mode == "extended" else None
        start_copy_in(pq, conn_a2, copy_sql, mode, stmt_name, f"{label}: a2_open")
        payload = f"{row_id}\ta2_ok_{row_id}\t\\N\n".encode("utf-8")
        assert put_copy_data(put_data_fn, conn_a2, payload) == 1, f"{label}: a2_put"
        assert pq.PQflush(conn_a2) == 0, f"{label}: a2_flush"
        assert int(put_end_fn(conn_a2, None)) == 1, f"{label}: a2_end"
        results = drain_results(pq, conn_a2)
        assert len(results) == 1, (label, results)
        assert_command_ok(results[0], "COPY 1", f"{label}: a2_complete")
        assert pq.transaction_status(conn_a2) == PQTRANS_IDLE

        expected = S0_ROWS + [[str(row_id), f"a2_ok_{row_id}", None]]
        assert fetch_table_rows(pq, conn_b, table, f"{label}: b_sees_a2") == expected
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(conn_b, f"DELETE FROM public.{table} WHERE id = {row_id}"),
            ),
            "DELETE 1",
            f"{label}: cleanup_a2",
        )
        assert fetch_table_rows(pq, conn_b, table, f"{label}: s0_restored") == S0_ROWS
    finally:
        pq.finish(conn_a2)


def verify_explicit_tx_cancel_recovery(
    pq: LibpqClient,
    conn_a: Any,
    conn_b: Any,
    table: str,
    label: str,
) -> None:
    assert pq.transaction_status(conn_a) == PQTRANS_INERROR, (
        f"{label}: expected PQTRANS_INERROR after COPY IN cancel"
    )
    err_25p02 = observe(pq, pq.exec_simple(conn_a, "SELECT 1"))
    assert_fatal_error(err_25p02, "25P02", f"{label}: aborted_tx_probe")
    assert pq.transaction_status(conn_a) == PQTRANS_INERROR

    rb = observe(pq, pq.exec_simple(conn_a, "ROLLBACK"))
    assert_command_ok(rb, "ROLLBACK", f"{label}: rollback")
    assert pq.transaction_status(conn_a) == PQTRANS_IDLE
    assert fetch_table_rows(pq, conn_a, table, f"{label}: conn_a_s0") == S0_ROWS
    verify_b_lock_and_s0(pq, conn_b, table, label)


def run_protocol_suite(
    pq: LibpqClient,
    full_proto_fn: Any,
    put_data_fn: Any,
    put_end_fn: Any,
    pq_socket_fn: Any,
    libc_shutdown: Any,
    port: int,
    shutdown_port: int,
    database: str,
    table: str,
    protocol: str,
) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    copy_text_sql = f"COPY public.{table} (id, v, note) FROM STDIN WITH (FORMAT text)"
    copy_csv_sql = f"COPY public.{table} (id, v, note) FROM STDIN WITH (FORMAT csv)"
    copy_bin_sql = f"COPY public.{table} (id, v, note) FROM STDIN WITH (FORMAT binary)"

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
        # Case 1: Baseline valid Text / CSV / Binary COPY IN control.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_baseline_valid_copy_in"
        start_copy_in(pq, conn_a, copy_text_sql, "simple", None, f"{label}_text")
        assert put_copy_data(put_data_fn, conn_a, b"10\tbase_txt\t\\N\n11\t\t\xc3\xa9_ok\n") == 1
        assert int(put_end_fn(conn_a, None)) == 1
        res = drain_results(pq, conn_a)
        assert len(res) == 1
        assert_command_ok(res[0], "COPY 2", f"{label}_text")

        start_copy_in(
            pq,
            conn_a,
            copy_csv_sql,
            "extended",
            f"st34_base_csv_{protocol.replace('.', '_')}",
            f"{label}_csv",
        )
        assert put_copy_data(put_data_fn, conn_a, b'12,"csv\nval",""\n13,,csv_n\n') == 1
        assert int(put_end_fn(conn_a, None)) == 1
        res = drain_results(pq, conn_a)
        assert len(res) == 1
        assert_command_ok(res[0], "COPY 2", f"{label}_csv")

        start_copy_in(
            pq,
            conn_a,
            copy_bin_sql,
            "extended",
            f"st34_base_bin_{protocol.replace('.', '_')}",
            f"{label}_bin",
        )
        bin_payload = build_binary_copy_payload([(14, "bin_val", None), (15, "", "é_bin")])
        assert put_copy_data(put_data_fn, conn_a, bin_payload) == 1
        assert int(put_end_fn(conn_a, None)) == 1
        res = drain_results(pq, conn_a)
        assert len(res) == 1
        assert_command_ok(res[0], "COPY 2", f"{label}_bin")

        assert fetch_table_rows(pq, conn_b, table, f"{label}: verify") == S0_ROWS + [
            ["10", "base_txt", None],
            ["11", "", "é_ok"],
            ["12", "csv\nval", ""],
            ["13", None, "csv_n"],
            ["14", "bin_val", None],
            ["15", "", "é_bin"],
        ]
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, f"DELETE FROM public.{table} WHERE id >= 10")),
            "DELETE 6",
            f"{label}: cleanup",
        )
        assert fetch_table_rows(pq, conn_b, table, f"{label}: s0_restored") == S0_ROWS
        checkpoint("verify_idle", label, protocol, 2)
        records.append({"case_id": label, "protocol": protocol, "formats": ["text", "csv", "binary"]})

        # ------------------------------------------------------------------
        # Case 2: Simple Q explicit TX + COPY-IN BLOCK -> real PQcancel.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_simple_tx_copy_in_block_pqcancel"
        assert_command_ok(observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", label)
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_a,
                    f"UPDATE public.{table} SET v = 'dirty_q_cancel' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_wait_barrier", 1, protocol)
        start_copy_in(pq, conn_a, copy_text_sql, "simple", None, label)
        partial_q = b"21\tpartial_q_cache"
        assert put_copy_data(put_data_fn, conn_a, b"20\tvalid_q_row\t\\N\n" + partial_q) == 1
        assert pq.PQflush(conn_a) == 0
        checkpoint("confirm_waiting", label, protocol, pid_a, 1, len(partial_q))

        assert fetch_table_rows(pq, conn_b, table, f"{label}: b_s0_during_wait") == S0_ROWS
        issue_pq_cancel(pq, conn_a, label)

        end_rc = int(put_end_fn(conn_a, None))
        assert end_rc in (1, -1), (label, end_rc, pq.error_message(conn_a))
        results = drain_results(pq, conn_a)
        assert len(results) >= 1, (label, "expected final PGresult")
        for r in results:
            assert r["status"] != PGRES_COMMAND_OK, (label, "must never report COPY n", r)
            assert not r["command"].startswith("COPY"), (label, r)
        assert_fatal_error(results[-1], "57014", label, "canceling statement due to user request")

        verify_explicit_tx_cancel_recovery(pq, conn_a, conn_b, table, label)
        checkpoint("verify_idle", label, protocol, 2)
        verify_fresh_a2_copy_recovery(
            pq, full_proto_fn, put_data_fn, put_end_fn,
            port, database, table, protocol, conn_b, 91, "simple", f"{label}_a2",
        )
        checkpoint("verify_idle", f"{label}_after_a2", protocol, 2)
        records.append({"case_id": label, "protocol": protocol, "sqlstate": "57014"})

        # ------------------------------------------------------------------
        # Case 3: Extended Query explicit TX + CSV COPY-IN BLOCK -> real PQcancel.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_extended_tx_copy_in_block_pqcancel"
        assert_command_ok(observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", label)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_a,
                    f"UPDATE public.{table} SET v = 'dirty_ext_cancel' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_wait_barrier", 1, protocol)
        start_copy_in(
            pq,
            conn_a,
            copy_csv_sql,
            "extended",
            f"st34_ext_cancel_{protocol.replace('.', '_')}",
            label,
        )
        partial_csv = b'31,"partial_csv_cache'
        assert put_copy_data(put_data_fn, conn_a, b'30,valid_csv_row,""\n' + partial_csv) == 1
        assert pq.PQflush(conn_a) == 0
        checkpoint("confirm_waiting", label, protocol, pid_a, 1, len(partial_csv))

        assert fetch_table_rows(pq, conn_b, table, f"{label}: b_s0_during_wait") == S0_ROWS
        issue_pq_cancel(pq, conn_a, label)

        end_rc = int(put_end_fn(conn_a, None))
        assert end_rc in (1, -1), (label, end_rc, pq.error_message(conn_a))
        results = drain_results(pq, conn_a)
        assert len(results) >= 1, (label, "expected final PGresult")
        for r in results:
            assert r["status"] != PGRES_COMMAND_OK, (label, "must never report COPY n", r)
            assert not r["command"].startswith("COPY"), (label, r)
        assert_fatal_error(results[-1], "57014", label, "canceling statement due to user request")

        verify_explicit_tx_cancel_recovery(pq, conn_a, conn_b, table, label)
        checkpoint("verify_idle", label, protocol, 2)
        verify_fresh_a2_copy_recovery(
            pq, full_proto_fn, put_data_fn, put_end_fn,
            port, database, table, protocol, conn_b, 92, "extended", f"{label}_a2",
        )
        checkpoint("verify_idle", f"{label}_after_a2", protocol, 2)
        records.append({"case_id": label, "protocol": protocol, "sqlstate": "57014"})

        # ------------------------------------------------------------------
        # Case 4: Simple Q explicit TX + COPY-IN BLOCK -> peer EOF (`SHUT_RDWR`).
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_simple_tx_copy_in_block_eof"
        conn_eof = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_eof = pq.backend_pid(conn_eof)
        assert pid_eof > 0 and pid_eof not in (pid_a, pid_b)
        assert_command_ok(observe(pq, pq.exec_simple(conn_eof, "BEGIN")), "BEGIN", label)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_eof,
                    f"UPDATE public.{table} SET v = 'dirty_eof' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_wait_barrier", 1, protocol)
        start_copy_in(pq, conn_eof, copy_text_sql, "simple", None, label)
        partial_eof = b"41\tpartial_eof_cache"
        assert put_copy_data(put_data_fn, conn_eof, b"40\tvalid_eof_row\tok\n" + partial_eof) == 1
        assert pq.PQflush(conn_eof) == 0
        checkpoint("confirm_waiting", label, protocol, pid_eof, 1, len(partial_eof))

        assert fetch_table_rows(pq, conn_b, table, f"{label}: b_s0_during_wait") == S0_ROWS
        eof_fd = int(pq_socket_fn(conn_eof))
        assert eof_fd >= 0
        assert int(libc_shutdown(eof_fd, pysocket.SHUT_RDWR)) == 0
        _ = int(put_end_fn(conn_eof, None))
        for r in drain_results(pq, conn_eof):
            assert r["status"] != PGRES_COMMAND_OK, (label, "EOF must never report COPY n", r)
            assert not r["command"].startswith("COPY"), (label, r)
        pq.finish(conn_eof)
        conn_eof = None

        checkpoint("verify_idle", label, protocol, 2)
        verify_b_lock_and_s0(pq, conn_b, table, label)
        verify_fresh_a2_copy_recovery(
            pq, full_proto_fn, put_data_fn, put_end_fn,
            port, database, table, protocol, conn_b, 93, "simple", f"{label}_a2",
        )
        checkpoint("verify_idle", f"{label}_after_a2", protocol, 2)
        records.append({"case_id": label, "protocol": protocol, "disconnect": "SHUT_RDWR"})

        # ------------------------------------------------------------------
        # Case 5: Dedicated shutdown server during active COPY-IN BLOCK.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_copy_in_block_server_shutdown"
        conn_sh = connect_libpq(pq, full_proto_fn, shutdown_port, database, protocol)
        pid_sh = pq.backend_pid(conn_sh)
        assert pid_sh > 0
        assert_command_ok(observe(pq, pq.exec_simple(conn_sh, "BEGIN")), "BEGIN", label)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_sh,
                    f"UPDATE public.{table} SET v = 'dirty_shutdown' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        checkpoint("arm_wait_barrier", 1, protocol)
        start_copy_in(pq, conn_sh, copy_text_sql, "simple", None, label)
        partial_sh = b"51\tpartial_sh_cache"
        assert put_copy_data(put_data_fn, conn_sh, b"50\tvalid_sh_row\tok\n" + partial_sh) == 1
        assert pq.PQflush(conn_sh) == 0

        # Rust confirms WaitingForNextInput on the dedicated shutdown server,
        # calls shutdown_server.close(), asserts all-zero convergence + listener
        # closed + MySQL S0, then replies `continue`.
        checkpoint("trigger_shutdown", label, protocol, pid_sh, 1, len(partial_sh))

        _ = int(put_end_fn(conn_sh, None))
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
        verify_fresh_a2_copy_recovery(
            pq, full_proto_fn, put_data_fn, put_end_fn,
            port, database, table, protocol, conn_b, 94, "simple", f"{label}_a2",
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
            "usage: pg_lifecycle_34.py <pg_port> <shutdown_pg_port_30> <shutdown_pg_port_32> <database> <table>"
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

    put_data_fn = getattr(pq._lib, "PQputCopyData")
    put_data_fn.restype = c.c_int
    put_data_fn.argtypes = [c.c_void_p, c.c_void_p, c.c_int]

    put_end_fn = getattr(pq._lib, "PQputCopyEnd")
    put_end_fn.restype = c.c_int
    put_end_fn.argtypes = [c.c_void_p, c.c_char_p]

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
                put_data_fn,
                put_end_fn,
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
    print(f"PG_LIFECYCLE_34_SUMMARY {json.dumps(summary)}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
