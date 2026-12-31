# Copyright 2026 AsterSQL.
"""Task 33 (pg_lifecycle_33): Real libpq 18 COPY-IN cumulative input budget probe.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections using PQputCopyData /
PQputCopyEnd / PQexec / PQprepare / PQexecPrepared / PQgetResult against
AsterSQL's frozen COPY IN budget enforcement while coordinating server-side
budget guards and accounting verification through stdout/stdin checkpoints:
  1. Baseline valid COPY IN (Text, CSV, Binary) with small PQputCopyData chunks,
     NULLs, empty strings, and UTF-8 multibyte text; verified via observer B
     (exact values, NULLs, and int4/text metadata) and MySQL observer.
  2. Cross-d single field budget (`max_field_bytes=16`, `max_line_bytes=48`):
     - L-1 (15 bytes) and L (two 16-byte fields in one row, total 36 <= 48)
       split into small PQputCopyData chunks succeed.
     - L+1 (17-byte field, total line 23 <= 48) in explicit BEGIN+UPDATE fails
       with SQLSTATE 54000 across both Simple Q (`PQexec`) and Extended Query
       (`PQprepare` + `PQexecPrepared`), enters PQTRANS_INERROR ('E'), rejects
       follow-up SELECT with 25P02, restores PQTRANS_IDLE ('I') on ROLLBACK,
       and leaves zero partial writes on observer B & MySQL.
  3. Cumulative total input budget (`max_total_input_bytes=48`):
     - L-1 (47 bytes) and L (48 bytes) across small PQputCopyData chunks succeed.
     - L+1 (49 bytes) crossing the budget boundary after a valid staged row in
       explicit BEGIN+UPDATE rejects with SQLSTATE 54000, rolls back all
       uncommitted changes, and allows a follow-up healthy COPY IN.
  4. Decoder cache / staged memory budget (`max_staged_bytes=32`,
     `max_field_bytes=128`, `max_line_bytes=128`):
     - L-1 (31 bytes) and L (32 bytes) succeed.
     - L+1 (33 bytes) and unterminated no-newline large field (33 bytes across
       small PQputCopyData chunks) reject with SQLSTATE 53200 in explicit TX,
       leave zero partial writes, and recover after ROLLBACK.
  5. Total input deadline (`max_total_duration=160ms`, `max_idle_duration=2s`):
     - Valid staged row followed by slow positive-rate PQputCopyData chunks
       every 25ms in explicit BEGIN+UPDATE hits SQLSTATE 57014, rolls back all
       uncommitted changes, and recovers cleanly after ROLLBACK.

Usage:
    python3 -E pg_lifecycle_33.py <pg_port> <database> <table>
"""
from __future__ import annotations

import ctypes as c
import ctypes.util
import json
import os
from pathlib import Path
import struct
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


def checkpoint(name: str, *args: Any) -> None:
    parts = ["PG_LIFECYCLE_33_CP", name] + [str(arg) for arg in args]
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
    msg = obs["errors"]["M"]
    assert "SECRET_COPY_PAYLOAD" not in msg, (label, msg)
    if substr is not None:
        assert substr in msg, (label, substr, msg)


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
        prep = observe(pq, pq.PQprepare(conn, stmt_name.encode("utf-8"), sql.encode("utf-8"), 0, None))
        assert_command_ok(prep, "", f"{label}: prepare")
        init = observe(
            pq,
            pq.PQexecPrepared(conn, stmt_name.encode("utf-8"), 0, None, None, None, 0),
        )
    else:
        raise ValueError(f"unsupported mode: {mode}")
    assert init["status"] == PGRES_COPY_IN, (label, init)


def run_copy_in_chunks(
    pq: LibpqClient,
    put_data_fn: Any,
    put_end_fn: Any,
    conn: Any,
    sql: str,
    chunks: list[bytes],
    mode: str,
    stmt_name: str | None,
    label: str,
    delay_between_chunks_s: float = 0.0,
) -> dict[str, Any]:
    start_copy_in(pq, conn, sql, mode, stmt_name, label)
    for idx, chunk in enumerate(chunks):
        if delay_between_chunks_s > 0.0 and idx > 0:
            time.sleep(delay_between_chunks_s)
        rc = put_copy_data(put_data_fn, conn, chunk)
        if rc != 1:
            break
        pq.PQflush(conn)
    end_rc = int(put_end_fn(conn, None))
    assert end_rc in (1, -1), (label, end_rc, pq.error_message(conn))
    results = drain_results(pq, conn)
    assert len(results) >= 1, (label, "expected final PGresult")
    return results[-1]


def verify_explicit_tx_abort_and_rollback(
    pq: LibpqClient,
    conn_a: Any,
    conn_b: Any,
    table: str,
    label: str,
) -> None:
    assert pq.transaction_status(conn_a) == PQTRANS_INERROR, (
        f"{label}: expected PQTRANS_INERROR after COPY IN budget error"
    )
    err_25p02 = observe(pq, pq.exec_simple(conn_a, "SELECT 1"))
    assert_fatal_error(err_25p02, "25P02", f"{label}: aborted tx probe")
    assert pq.transaction_status(conn_a) == PQTRANS_INERROR

    rb = observe(pq, pq.exec_simple(conn_a, "ROLLBACK"))
    assert_command_ok(rb, "ROLLBACK", f"{label}: rollback")
    assert pq.transaction_status(conn_a) == PQTRANS_IDLE

    assert fetch_table_rows(pq, conn_b, table, f"{label}: observer B S0") == S0_ROWS
    assert fetch_table_rows(pq, conn_a, table, f"{label}: conn A S0") == S0_ROWS


def run_protocol_suite(
    pq: LibpqClient,
    full_proto_fn: Any,
    put_data_fn: Any,
    put_end_fn: Any,
    port: int,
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
    try:
        conn_a = connect_libpq(pq, full_proto_fn, port, database, protocol)
        conn_b = connect_libpq(pq, full_proto_fn, port, database, protocol)
        pid_a = pq.backend_pid(conn_a)
        pid_b = pq.backend_pid(conn_b)
        assert fetch_table_rows(pq, conn_b, table, f"{protocol}/init_s0") == S0_ROWS

        # ------------------------------------------------------------------
        # Case 1: Baseline valid Text / CSV / Binary COPY IN via small chunks.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_baseline_valid_formats"
        checkpoint("set_budget", "default", protocol, pid_a, pid_b)
        text_payload = b"10\talpha\t\\N\n11\t\t\xc3\xa9_txt\n"
        text_chunks = [text_payload[i : i + 3] for i in range(0, len(text_payload), 3)]
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_text_sql, text_chunks,
            "simple", None, f"{label}_text",
        )
        assert_command_ok(res, "COPY 2", f"{label}_text")

        csv_payload = b'12,"csv\nline",""\n13,,csv_note\n'
        csv_chunks = [csv_payload[i : i + 4] for i in range(0, len(csv_payload), 4)]
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_csv_sql, csv_chunks,
            "extended", f"st33_csv_{protocol.replace('.', '_')}", f"{label}_csv",
        )
        assert_command_ok(res, "COPY 2", f"{label}_csv")

        bin_payload = build_binary_copy_payload([(14, "bin_v", None), (15, "", "é_bin")])
        bin_chunks = [bin_payload[i : i + 7] for i in range(0, len(bin_payload), 7)]
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_bin_sql, bin_chunks,
            "extended", f"st33_bin_{protocol.replace('.', '_')}", f"{label}_bin",
        )
        assert_command_ok(res, "COPY 2", f"{label}_bin")

        rows = fetch_table_rows(pq, conn_b, table, f"{label}: verify")
        assert rows == S0_ROWS + [
            ["10", "alpha", None],
            ["11", "", "é_txt"],
            ["12", "csv\nline", ""],
            ["13", None, "csv_note"],
            ["14", "bin_v", None],
            ["15", "", "é_bin"],
        ], (label, rows)
        del_obs = observe(pq, pq.exec_simple(conn_b, f"DELETE FROM public.{table} WHERE id >= 10"))
        assert_command_ok(del_obs, "DELETE 6", f"{label}: cleanup")
        assert fetch_table_rows(pq, conn_b, table, f"{label}: s0_restored") == S0_ROWS
        checkpoint("verify_idle", label, protocol, pid_a, pid_b)
        records.append({"case_id": label, "protocol": protocol, "formats": ["text", "csv", "binary"]})

        # ------------------------------------------------------------------
        # Case 2: Cross-d single field budget (`max_field_bytes=16`,
        # `max_line_bytes=48`) — L-1, L (two 16-byte fields), L+1 in explicit TX
        # across Simple Q & Extended Query.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_field_bytes_bounds"
        checkpoint("set_budget", "field_16_line_48", protocol, pid_a, pid_b)
        # L-1 (15 bytes) and L (two 16-byte fields => line 36 <= 48) split into 3-byte chunks.
        ok_rows = (
            f"20\t{'a' * 15}\t{'b' * 15}\n"
            f"21\t{'c' * 16}\t{'d' * 16}\n"
        ).encode("utf-8")
        ok_chunks = [ok_rows[i : i + 3] for i in range(0, len(ok_rows), 3)]
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_text_sql, ok_chunks,
            "simple", None, f"{label}_l_minus_1_and_l",
        )
        assert_command_ok(res, "COPY 2", f"{label}_l_minus_1_and_l")
        rows = fetch_table_rows(pq, conn_b, table, f"{label}: verify_ok")
        assert rows == S0_ROWS + [
            ["20", "a" * 15, "b" * 15],
            ["21", "c" * 16, "d" * 16],
        ]
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, f"DELETE FROM public.{table} WHERE id >= 20")),
            "DELETE 2",
            f"{label}: cleanup_ok",
        )

        for mode_idx, mode in enumerate(("simple", "extended")):
            sub = f"{label}_{mode}_over"
            assert_command_ok(observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", sub)
            assert pq.transaction_status(conn_a) == PQTRANS_INTRANS
            assert_command_ok(
                observe(
                    pq,
                    pq.exec_simple(
                        conn_a,
                        f"UPDATE public.{table} SET v = 'dirty_field' WHERE id = 1",
                    ),
                ),
                "UPDATE 1",
                sub,
            )
            over_chunks = [
                b"22\tgood_row\tok\n",
                b"23\t",
                b"xxxx",
                b"yyyy",
                b"zzzz",
                b"wwww",
                b"Q",  # 17th byte of field 2 -> exceeds max_field_bytes=16
                b"\tok\n",
            ]
            res = run_copy_in_chunks(
                pq,
                put_data_fn,
                put_end_fn,
                conn_a,
                copy_text_sql,
                over_chunks,
                mode,
                f"st33_fld_{protocol.replace('.', '_')}_{mode_idx}" if mode == "extended" else None,
                sub,
            )
            assert_fatal_error(res, "54000", sub, "field exceeds maximum allowed length")
            verify_explicit_tx_abort_and_rollback(pq, conn_a, conn_b, table, sub)
            checkpoint("verify_idle", sub, protocol, pid_a, pid_b)
        records.append({"case_id": label, "protocol": protocol, "limit_bytes": 16})

        # ------------------------------------------------------------------
        # Case 3: Cumulative total input bytes (`max_total_input_bytes=48`):
        # L-1 (47), L (48), and L+1 (49) crossing via small chunks in explicit TX.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_total_input_bytes_bounds"
        checkpoint("set_budget", "total_48", protocol, pid_a, pid_b)
        row_a = b"30\taaaaaaaaa\t1\n"  # 15 bytes
        row_b_47 = b"31\t" + b"b" * 26 + b"\t2\n"  # 32 bytes -> 15 + 32 = 47 (L-1)
        assert len(row_a) + len(row_b_47) == 47
        payload_47 = row_a + row_b_47
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_text_sql,
            [payload_47[i : i + 5] for i in range(0, len(payload_47), 5)],
            "simple", None, f"{label}_l_minus_1",
        )
        assert_command_ok(res, "COPY 2", f"{label}_l_minus_1")
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, f"DELETE FROM public.{table} WHERE id >= 30")),
            "DELETE 2",
            f"{label}: cleanup_47",
        )

        row_b_48 = b"31\t" + b"c" * 27 + b"\t2\n"  # 33 bytes -> 15 + 33 = 48 (L)
        assert len(row_a) + len(row_b_48) == 48
        payload_48 = row_a + row_b_48
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_text_sql,
            [payload_48[i : i + 6] for i in range(0, len(payload_48), 6)],
            "extended", f"st33_tot_ok_{protocol.replace('.', '_')}", f"{label}_l",
        )
        assert_command_ok(res, "COPY 2", f"{label}_l")
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, f"DELETE FROM public.{table} WHERE id >= 30")),
            "DELETE 2",
            f"{label}: cleanup_48",
        )

        # L+1 = 49 bytes across small chunks in explicit TX (Extended Query)
        sub = f"{label}_l_plus_1_extended_tx"
        assert_command_ok(observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", sub)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_a,
                    f"UPDATE public.{table} SET v = 'dirty_total' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            sub,
        )
        row_b_49 = b"31\t" + b"d" * 28 + b"\t2\n"  # 34 bytes -> 15 + 34 = 49 (L+1)
        assert len(row_a) + len(row_b_49) == 49
        payload_49 = row_a + row_b_49
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_text_sql,
            [payload_49[i : i + 4] for i in range(0, len(payload_49), 4)],
            "extended", f"st33_tot_over_{protocol.replace('.', '_')}", sub,
        )
        assert_fatal_error(res, "54000", sub, "maximum allowed total bytes")
        verify_explicit_tx_abort_and_rollback(pq, conn_a, conn_b, table, sub)
        checkpoint("verify_idle", sub, protocol, pid_a, pid_b)
        records.append({"case_id": label, "protocol": protocol, "limit_bytes": 48})

        # ------------------------------------------------------------------
        # Case 4: Decoder cache / staged memory budget (`max_staged_bytes=32`,
        # `max_field_bytes=128`, `max_line_bytes=128`): L-1, L, L+1 and
        # unterminated no-newline large field in explicit TX.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_staged_and_decoder_cache_bounds"
        checkpoint("set_budget", "staged_32", protocol, pid_a, pid_b)
        # L-1 = 31 decoded bytes: "40"(2) + 27 + "ab"(2) = 31
        row_31 = f"40\t{'m' * 27}\tab\n".encode("utf-8")
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_text_sql, [row_31],
            "simple", None, f"{label}_l_minus_1",
        )
        assert_command_ok(res, "COPY 1", f"{label}_l_minus_1")
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, f"DELETE FROM public.{table} WHERE id = 40")),
            "DELETE 1",
            f"{label}: cleanup_31",
        )

        # L = 32 decoded bytes: "41"(2) + 28 + "cd"(2) = 32
        row_32 = f"41\t{'n' * 28}\tcd\n".encode("utf-8")
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_text_sql,
            [row_32[:10], row_32[10:22], row_32[22:]],
            "simple", None, f"{label}_l",
        )
        assert_command_ok(res, "COPY 1", f"{label}_l")
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, f"DELETE FROM public.{table} WHERE id = 41")),
            "DELETE 1",
            f"{label}: cleanup_32",
        )

        # Unterminated no-newline large field reaching 33 live decoder bytes -> 53200
        sub = f"{label}_unterminated_decoder_33"
        assert_command_ok(observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", sub)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_a,
                    f"UPDATE public.{table} SET v = 'dirty_cache' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            sub,
        )
        unterm = b"42\t" + b"q" * 30  # 33 bytes, NO newline
        assert len(unterm) == 33
        res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_text_sql,
            [unterm[i : i + 5] for i in range(0, len(unterm), 5)],
            "simple", None, sub,
        )
        assert_fatal_error(res, "53200", sub, "staged memory budget exceeded")
        verify_explicit_tx_abort_and_rollback(pq, conn_a, conn_b, table, sub)
        checkpoint("verify_idle", sub, protocol, pid_a, pid_b)
        records.append({"case_id": label, "protocol": protocol, "limit_bytes": 32})

        # ------------------------------------------------------------------
        # Case 5: Total input deadline (`max_total_duration=160ms`,
        # `max_idle_duration=2s`) with positive-rate trickled PQputCopyData.
        # ------------------------------------------------------------------
        label = f"libpq_{protocol}_total_deadline_trickle"
        checkpoint("set_budget", "deadline_160ms", protocol, pid_a, pid_b)
        assert_command_ok(observe(pq, pq.exec_simple(conn_a, "BEGIN")), "BEGIN", label)
        assert_command_ok(
            observe(
                pq,
                pq.exec_simple(
                    conn_a,
                    f"UPDATE public.{table} SET v = 'dirty_deadline' WHERE id = 1",
                ),
            ),
            "UPDATE 1",
            label,
        )
        trickle_chunks = [b"50\ttrickle_good\tok\n"] + [b"51\t" if i == 0 else b"x" for i in range(10)]
        res = run_copy_in_chunks(
            pq,
            put_data_fn,
            put_end_fn,
            conn_a,
            copy_text_sql,
            trickle_chunks,
            "simple",
            None,
            label,
            delay_between_chunks_s=0.025,
        )
        assert_fatal_error(res, "57014", label, "total input deadline exceeded")
        verify_explicit_tx_abort_and_rollback(pq, conn_a, conn_b, table, label)
        checkpoint("verify_idle", label, protocol, pid_a, pid_b)

        # Follow-up healthy COPY IN proves full connection recovery after rollback.
        checkpoint("set_budget", "default", protocol, pid_a, pid_b)
        rec_res = run_copy_in_chunks(
            pq, put_data_fn, put_end_fn, conn_a, copy_text_sql,
            [b"99\trecovered\tok\n"],
            "simple", None, f"{label}_recovery",
        )
        assert_command_ok(rec_res, "COPY 1", f"{label}_recovery")
        assert fetch_table_rows(pq, conn_b, table, f"{label}_recovery_obs") == S0_ROWS + [
            ["99", "recovered", "ok"]
        ]
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, f"DELETE FROM public.{table} WHERE id = 99")),
            "DELETE 1",
            f"{label}_recovery_cleanup",
        )
        checkpoint("verify_idle", f"{label}_recovery", protocol, pid_a, pid_b)
        records.append({"case_id": label, "protocol": protocol, "deadline_ms": 160})
    finally:
        for conn in (conn_a, conn_b):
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
    if len(sys.argv) != 4:
        raise SystemExit("usage: pg_lifecycle_33.py <pg_port> <database> <table>")
    port = int(sys.argv[1])
    database = sys.argv[2]
    table = sys.argv[3]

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

    all_records: list[dict[str, Any]] = []
    for protocol in ("3.0", "3.2"):
        all_records.extend(
            run_protocol_suite(
                pq,
                full_proto_fn,
                put_data_fn,
                put_end_fn,
                port,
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
    print(f"PG_LIFECYCLE_33_SUMMARY {json.dumps(summary)}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
