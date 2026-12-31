# Copyright 2026 AsterSQL.
"""Task 32 (pg_lifecycle_32): Blocked-send cancel & disconnect libpq 18 probe.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections using single-row mode
(`PQsendQuery` / `PQsendQueryPrepared` + `PQsetSingleRowMode` + `PQgetResult`)
against AsterSQL's blocked-send paths:
  1. Simple Q explicit-tx dirty write + CleanBoundary blocked-send + PQcancel:
     - Receives complete prefix DataRows 1..3 (including uncommitted dirty v),
       server blocks at DataRow #4 with 0 bytes written (clean boundary).
     - Independent PQcancel wakes the blocked send promptly -> next PQgetResult
       returns PGRES_FATAL_ERROR with SQLSTATE 57014 (no PGRES_TUPLES_OK, no
       extra PGRES_SINGLE_TUPLE).
     - Transaction enters PQTRANS_INERROR ('E'); follow-up SELECT returns 25P02;
       ROLLBACK restores PQTRANS_IDLE ('I'); full 96-row recovery query succeeds
       with exact SHA-256 digest and int4/text metadata.
  2. Extended Query (`PQprepare` + `PQsendQueryPrepared`) explicit-tx dirty write
     + CleanBoundary blocked-send + PQcancel + recovery round:
     - Same clean-boundary 57014 / 25P02 / ROLLBACK / full 96-row recovery
       contract over Extended Query protocol.
  3. Simple Q explicit-tx dirty write + PartialFrame (half-frame) blocked-send +
     PQcancel:
     - Receives complete prefix DataRows 1..3, server writes an incomplete prefix
       of DataRow #4 and blocks mid-frame.
     - PQcancel wakes the blocked send promptly and closes the connection
       without appending ErrorResponse(57014), FATAL, or CommandComplete onto the
       half-frame; libpq observes connection failure (never PGRES_TUPLES_OK,
       never SQLSTATE 57014), and server rolls back the uncommitted write and
       releases row 1 lock (verified by observer B).
  4. Real OS kernel blocked-send (tuned small SO_RCVBUF, no server pause hook) +
     peer disconnect (`shutdown(PQsocket(conn), SHUT_RDWR)`):
     - Client tunes SO_RCVBUF to 16 KiB, reads 1 prefix row and pauses until
       server confirms real kernel send-buffer stall (`active_writing_frames>=1`
       and `current_write_stall_nanos>=50ms`), then disconnects without Terminate.
     - Server wakes promptly within finite deadline, rolls back uncommitted
       write, releases row 1 lock, and reclaims all resources.

Usage:
    python3 -E pg_lifecycle_32.py <pg_port> <database> <table> <expected_digest_sha256>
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

PGRES_SINGLE_TUPLE = 9
OID_INT4 = 23
OID_TEXT = 25
TOTAL_ROWS = 96
PREFIX_ROWS = 3
TUNED_RCVBUF_BYTES = 16 * 1024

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
    parts = ["PG_LIFECYCLE_32_CP", name] + [str(arg) for arg in args]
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


def assert_large_fields(fields: list[dict[str, Any]], label: str) -> None:
    assert [f["name"] for f in fields] == ["id", "v", "label", "payload"], (
        label,
        fields,
    )
    assert fields[0]["oid"] == OID_INT4 and fields[0]["size"] == 4, (label, fields[0])
    assert fields[1]["oid"] == OID_INT4 and fields[1]["size"] == 4, (label, fields[1])
    assert fields[2]["oid"] == OID_TEXT and fields[2]["size"] == -1, (label, fields[2])
    assert fields[3]["oid"] == OID_TEXT and fields[3]["size"] == -1, (label, fields[3])


def assert_prefix_rows(
    rows: list[list[str | None]], expected_v1: str, label: str
) -> None:
    assert len(rows) == PREFIX_ROWS, (label, len(rows))
    assert rows[0][:3] == ["1", expected_v1, "row_001"], (label, rows[0][:3])
    assert rows[1][:3] == ["2", "20", None], (label, rows[1][:3])
    assert rows[2][:3] == ["3", "30", ""], (label, rows[2][:3])
    for idx, row in enumerate(rows, start=1):
        assert isinstance(row[3], str) and row[3].startswith(f"row-{idx:03}-"), (
            label,
            idx,
            row[3][:24] if row[3] else None,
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


def send_pq_cancel(pq: LibpqClient, conn: Any, label: str) -> None:
    cancel_obj = pq.PQgetCancel(conn)
    assert cancel_obj, f"{label}: PQgetCancel returned NULL"
    try:
        errbuf = c.create_string_buffer(256)
        assert bool(pq.PQcancel(cancel_obj, errbuf, len(errbuf))), (
            f"{label}: PQcancel failed: {errbuf.value!r}"
        )
    finally:
        pq.PQfreeCancel(cancel_obj)


def read_single_row_prefix(
    pq: LibpqClient,
    conn: Any,
    count: int,
    label: str,
) -> list[list[str | None]]:
    rows: list[list[str | None]] = []
    for idx in range(count):
        res = pq.PQgetResult(conn)
        assert res, f"{label}: PQgetResult returned NULL at prefix row {idx + 1}"
        obs = observe(pq, res)
        assert obs["status"] == PGRES_SINGLE_TUPLE, (label, idx, obs)
        assert len(obs["rows_text"]) == 1, (label, idx, obs)
        if idx == 0:
            assert_large_fields(obs["fields"], f"{label}:fields")
        rows.append(obs["rows_text"][0])
    return rows


def drain_results_expect_cancel_57014(
    pq: LibpqClient,
    conn: Any,
    label: str,
) -> None:
    saw_57014 = False
    while True:
        res = pq.PQgetResult(conn)
        if not res:
            break
        obs = observe(pq, res)
        assert obs["status"] != PGRES_TUPLES_OK, (
            f"{label}: clean blocked-send cancel must NOT report PGRES_TUPLES_OK: {obs}"
        )
        assert obs["status"] != PGRES_SINGLE_TUPLE, (
            f"{label}: clean blocked-send cancel must NOT emit blocked row: {obs}"
        )
        assert_fatal_error(obs, "57014", f"{label}:cancel_57014")
        saw_57014 = True
    assert saw_57014, f"{label}: expected PGRES_FATAL_ERROR(57014) after PQcancel"


def drain_results_expect_broken_close(
    pq: LibpqClient,
    conn: Any,
    label: str,
) -> None:
    saw_error = False
    while True:
        res = pq.PQgetResult(conn)
        if not res:
            break
        obs = observe(pq, res)
        assert obs["status"] != PGRES_TUPLES_OK, (
            f"{label}: half-frame/disconnect must NOT report PGRES_TUPLES_OK: {obs}"
        )
        assert obs["status"] != PGRES_SINGLE_TUPLE, (
            f"{label}: half-frame/disconnect must NOT emit complete blocked row: {obs}"
        )
        assert obs["errors"].get("C") != "57014", (
            f"{label}: half-frame close must NOT append server ErrorResponse(57014): {obs}"
        )
        assert obs["status"] == PGRES_FATAL_ERROR, (label, obs)
        saw_error = True
    assert saw_error or pq.status(conn) != CONNECTION_OK, (
        f"{label}: expected libpq fatal connection error on half-frame close"
    )


def verify_b_lock_released(
    pq: LibpqClient, conn_b: Any, update_sql: str, sample_sql: str, label: str
) -> None:
    assert_sample_s0(
        observe(pq, pq.exec_simple(conn_b, sample_sql)), f"{label}:b_s0"
    )
    assert_command_ok(
        observe(pq, pq.exec_simple(conn_b, "BEGIN")), "BEGIN", f"{label}:b_begin"
    )
    assert_command_ok(
        observe(pq, pq.exec_simple(conn_b, update_sql)),
        "UPDATE 1",
        f"{label}:b_upd",
        expected_tuples="1",
    )
    assert_command_ok(
        observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
        "ROLLBACK",
        f"{label}:b_rb",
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


def run_protocol_suite(
    pq: LibpqClient,
    full_proto_fn: Any,
    pq_socket_fn: Any,
    set_single_row_fn: Any,
    send_prepared_fn: Any,
    libc_shutdown: Any,
    libc_setsockopt: Any,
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
    upd_clean_simple = f"UPDATE public.{table} SET v = 3211 WHERE id = 1"
    upd_clean_ext = f"UPDATE public.{table} SET v = 3212 WHERE id = 1"
    upd_partial_simple = f"UPDATE public.{table} SET v = 3213 WHERE id = 1"
    upd_real_eof = f"UPDATE public.{table} SET v = 3214 WHERE id = 1"
    upd_lock_probe = f"UPDATE public.{table} SET v = 3299 WHERE id = 1"

    conn_a = None
    conn_b = None
    conn_partial = None
    conn_real = None
    try:
        conn_a = connect_libpq(pq, full_proto_fn, port, database, protocol)
        conn_b = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_a = pq.backend_pid(conn_a)
        pid_b = pq.backend_pid(conn_b)
        assert pid_a > 0 and pid_b > 0 and pid_a != pid_b

        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:baseline_b",
        )

        # ------------------------------------------------------------------
        # 1. Simple Q explicit-tx + CleanBoundary blocked-send + PQcancel.
        # ------------------------------------------------------------------
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")),
            "BEGIN",
            f"{protocol}:clean_simple_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, upd_clean_simple)),
            "UPDATE 1",
            f"{protocol}:clean_simple_upd",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS

        checkpoint("arm_clean_simple", protocol, pid_a, pid_b)
        assert int(pq.PQsendQuery(conn_a, large_sql.encode("utf-8"))) == 1
        assert int(set_single_row_fn(conn_a)) == 1
        prefix_rows = read_single_row_prefix(
            pq, conn_a, PREFIX_ROWS, f"{protocol}:clean_simple"
        )
        assert_prefix_rows(prefix_rows, "3211", f"{protocol}:clean_simple_prefix")

        checkpoint("wait_clean_simple", protocol, pid_a, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_during_clean_simple",
        )
        send_pq_cancel(pq, conn_a, f"{protocol}:clean_simple")
        drain_results_expect_cancel_57014(
            pq, conn_a, f"{protocol}:clean_simple"
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR
        checkpoint("after_clean_simple", protocol, pid_a, pid_b)

        assert_fatal_error(
            observe(pq, pq.exec_simple(conn_a, sample_sql)),
            "25P02",
            f"{protocol}:clean_simple_25p02",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:clean_simple_rb",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE
        verify_b_lock_released(
            pq, conn_b, upd_lock_probe, sample_sql, f"{protocol}:clean_simple_lock"
        )
        obs_rec = observe(pq, pq.exec_simple(conn_a, large_sql))
        assert obs_rec["status"] == PGRES_TUPLES_OK
        assert obs_rec["command"] == f"SELECT {TOTAL_ROWS}"
        assert_large_fields(obs_rec["fields"], f"{protocol}:clean_simple_rec_fields")
        assert canonical_rows_digest_hex(obs_rec["rows_text"]) == expected_digest
        checkpoint("after_clean_simple_recovery", protocol, pid_a, pid_b)
        records.append(
            {
                "case_id": f"libpq_{protocol}_simple_clean_blocked_pqcancel_57014_recovery",
                "prefix_rows": PREFIX_ROWS,
                "sqlstate": "57014",
                "aborted_followup_sqlstate": "25P02",
            }
        )

        # ------------------------------------------------------------------
        # 2. Extended Query explicit-tx + CleanBoundary blocked-send + PQcancel.
        # ------------------------------------------------------------------
        stmt_name = f"s_l32_{protocol.replace('.', '_')}"
        assert_command_ok(
            observe(pq, pq.prepare(conn_a, stmt_name, large_sql)),
            "",
            f"{protocol}:clean_ext_prepare",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")),
            "BEGIN",
            f"{protocol}:clean_ext_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, upd_clean_ext)),
            "UPDATE 1",
            f"{protocol}:clean_ext_upd",
            expected_tuples="1",
        )
        checkpoint("arm_clean_ext", protocol, pid_a, pid_b)
        assert (
            int(
                send_prepared_fn(
                    conn_a,
                    stmt_name.encode("utf-8"),
                    0,
                    None,
                    None,
                    None,
                    0,
                )
            )
            == 1
        )
        assert int(set_single_row_fn(conn_a)) == 1
        ext_prefix = read_single_row_prefix(
            pq, conn_a, PREFIX_ROWS, f"{protocol}:clean_ext"
        )
        assert_prefix_rows(ext_prefix, "3212", f"{protocol}:clean_ext_prefix")

        checkpoint("wait_clean_ext", protocol, pid_a, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_during_clean_ext",
        )
        send_pq_cancel(pq, conn_a, f"{protocol}:clean_ext")
        drain_results_expect_cancel_57014(pq, conn_a, f"{protocol}:clean_ext")
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR
        checkpoint("after_clean_ext", protocol, pid_a, pid_b)

        assert_fatal_error(
            observe(pq, pq.exec_simple(conn_a, sample_sql)),
            "25P02",
            f"{protocol}:clean_ext_25p02",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:clean_ext_rb",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE
        obs_ext_rec = observe(pq, pq.exec_prepared(conn_a, stmt_name))
        assert obs_ext_rec["status"] == PGRES_TUPLES_OK
        assert obs_ext_rec["command"] == f"SELECT {TOTAL_ROWS}"
        assert_large_fields(obs_ext_rec["fields"], f"{protocol}:clean_ext_rec_fields")
        assert canonical_rows_digest_hex(obs_ext_rec["rows_text"]) == expected_digest
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, f"DEALLOCATE {stmt_name}")),
            "DEALLOCATE",
            f"{protocol}:clean_ext_deallocate",
        )
        checkpoint("after_clean_ext_recovery", protocol, pid_a, pid_b)
        records.append(
            {
                "case_id": f"libpq_{protocol}_ext_clean_blocked_pqcancel_57014_recovery",
                "prefix_rows": PREFIX_ROWS,
                "sqlstate": "57014",
                "aborted_followup_sqlstate": "25P02",
            }
        )

        # ------------------------------------------------------------------
        # 3. Simple Q explicit-tx + PartialFrame (half-frame) blocked-send +
        #    PQcancel -> closes without appending E(57014)/FATAL/C/Z, rolls back.
        # ------------------------------------------------------------------
        conn_partial = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_partial = pq.backend_pid(conn_partial)
        assert pid_partial > 0 and pid_partial not in (pid_a, pid_b)
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_partial, "BEGIN")),
            "BEGIN",
            f"{protocol}:partial_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_partial, upd_partial_simple)),
            "UPDATE 1",
            f"{protocol}:partial_upd",
            expected_tuples="1",
        )
        checkpoint("arm_partial_simple", protocol, pid_partial, pid_b)
        assert int(pq.PQsendQuery(conn_partial, large_sql.encode("utf-8"))) == 1
        assert int(set_single_row_fn(conn_partial)) == 1
        partial_prefix = read_single_row_prefix(
            pq, conn_partial, PREFIX_ROWS, f"{protocol}:partial_simple"
        )
        assert_prefix_rows(
            partial_prefix, "3213", f"{protocol}:partial_simple_prefix"
        )

        checkpoint("wait_partial_simple", protocol, pid_partial, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_during_partial_simple",
        )
        send_pq_cancel(pq, conn_partial, f"{protocol}:partial_simple")
        drain_results_expect_broken_close(
            pq, conn_partial, f"{protocol}:partial_simple"
        )
        pq.finish(conn_partial)
        conn_partial = None

        checkpoint("after_partial_simple", protocol, pid_partial, pid_b)
        verify_b_lock_released(
            pq, conn_b, upd_lock_probe, sample_sql, f"{protocol}:partial_lock"
        )
        records.append(
            {
                "case_id": f"libpq_{protocol}_simple_half_frame_blocked_pqcancel_close",
                "prefix_rows": PREFIX_ROWS,
                "half_frame_closed": True,
            }
        )

        # ------------------------------------------------------------------
        # 4. Real OS kernel blocked-send (small SO_RCVBUF, no server pause hook)
        #    + peer disconnect (`shutdown(SHUT_RDWR)`).
        # ------------------------------------------------------------------
        conn_real = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_real = pq.backend_pid(conn_real)
        assert pid_real > 0 and pid_real not in (pid_a, pid_b)
        real_fd = int(pq_socket_fn(conn_real))
        assert real_fd >= 0
        tune_socket_rcvbuf(libc_setsockopt, real_fd, TUNED_RCVBUF_BYTES)

        assert_command_ok(
            observe(pq, pq.exec_simple(conn_real, "BEGIN")),
            "BEGIN",
            f"{protocol}:real_eof_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_real, upd_real_eof)),
            "UPDATE 1",
            f"{protocol}:real_eof_upd",
            expected_tuples="1",
        )
        checkpoint("before_real_eof", protocol, pid_real, pid_b)
        assert int(pq.PQsendQuery(conn_real, large_sql.encode("utf-8"))) == 1
        assert int(set_single_row_fn(conn_real)) == 1
        first_row = read_single_row_prefix(
            pq, conn_real, 1, f"{protocol}:real_eof_row1"
        )
        assert first_row[0][:3] == ["1", "3214", "row_001"], (
            protocol,
            first_row[0][:3],
        )

        # Pause reading so the server genuinely fills the kernel TCP send buffer.
        checkpoint("wait_real_eof_blocked", protocol, pid_real, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_during_real_eof",
        )
        rc = int(libc_shutdown(real_fd, pysocket.SHUT_RDWR))
        assert rc == 0, f"{protocol}: shutdown(SHUT_RDWR) failed rc={rc}"
        while True:
            res = pq.PQgetResult(conn_real)
            if not res:
                break
            obs = observe(pq, res)
            assert obs["status"] != PGRES_TUPLES_OK, (
                f"{protocol}: real blocked EOF must NOT report PGRES_TUPLES_OK: {obs}"
            )
        pq.finish(conn_real)
        conn_real = None

        checkpoint("after_real_eof", protocol, pid_real, pid_b)
        verify_b_lock_released(
            pq, conn_b, upd_lock_probe, sample_sql, f"{protocol}:real_eof_lock"
        )
        records.append(
            {
                "case_id": f"libpq_{protocol}_real_os_blocked_disconnect_rollback",
                "disconnect_mode": "SHUT_RDWR",
            }
        )
    finally:
        if conn_real is not None:
            pq.finish(conn_real)
        if conn_partial is not None:
            pq.finish(conn_partial)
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
            "usage: pg_lifecycle_32.py <pg_port> <database> <table> <expected_digest_sha256>"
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

    set_single_row_fn = getattr(pq._lib, "PQsetSingleRowMode")
    set_single_row_fn.restype = c.c_int
    set_single_row_fn.argtypes = [c.c_void_p]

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
                pq_socket_fn,
                set_single_row_fn,
                send_prepared_fn,
                libc_shutdown,
                libc_setsockopt,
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
    print(f"PG_LIFECYCLE_32_SUMMARY {json.dumps(summary)}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
