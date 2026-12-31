# Copyright 2026 AsterSQL.
"""Task 31 (pg_lifecycle_31): Post-complete-DataRow cancel & EOF disconnect probe.

Drives real PostgreSQL 3.0 and 3.2 libpq 18 connections using single-row mode
(`PQsendQuery` / `PQsendQueryPrepared` + `PQsetSingleRowMode` + `PQgetResult`)
against AsterSQL's post-complete-DataRow barrier (`install_after_data_row_barrier_with_wake`):
  1. Simple Q normal control: client receives & verifies complete DataRows 1..3
     via PGRES_SINGLE_TUPLE while server pauses at the post-row barrier; after
     release, client receives remaining 45 rows + PGRES_TUPLES_OK ('SELECT 48')
     with exact SHA-256 digest and int4/text metadata.
  2. Simple Q explicit-tx dirty write + post-complete-DataRow PQcancel:
     client receives complete DataRows 1..3 (including uncommitted v=311 on id=1,
     NULL on id=2, empty string on id=3), then invokes PQgetCancel/PQcancel over
     an independent TCP connection:
       - Next PQgetResult returns PGRES_FATAL_ERROR with SQLSTATE 57014 (no
         further PGRES_SINGLE_TUPLE and no PGRES_TUPLES_OK)
       - Transaction enters PQTRANS_INERROR ('E'); follow-up SELECT returns 25P02
       - Observer B reads committed S0 throughout
       - ROLLBACK restores PQTRANS_IDLE ('I'), B locks & rolls back id=1, and A
         completes a full 48-row recovery query with exact SHA-256 digest.
  3. Extended Query (PQprepare + PQsendQueryPrepared) explicit-tx dirty write +
     post-complete-DataRow PQcancel:
       - Same post-row single-tuple prefix verification, real PQcancel -> 57014,
         no PGRES_TUPLES_OK, 25P02 -> ROLLBACK -> full 48-row PQexecPrepared
         recovery query with exact SHA-256 digest.
  4. Simple Q explicit-tx dirty write + post-complete-DataRow peer EOF
     (`shutdown(PQsocket(conn), SHUT_RDWR)`):
       - Client receives complete DataRows 1..3 (with dirty v=322), then shuts
         down the socket without Terminate or manual barrier release
       - Drain sees failure (never PGRES_TUPLES_OK)
       - Server reclaims all resources, rolls back uncommitted write to S0, and
         releases row 1 lock (verified by observer B).

Usage:
    python3 -E pg_lifecycle_31.py <pg_port> <database> <table> <expected_digest_sha256>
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
TOTAL_ROWS = 48
BARRIER_ROWS = 3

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
    parts = ["PG_LIFECYCLE_31_CP", name] + [str(arg) for arg in args]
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
    assert len(rows) == BARRIER_ROWS, (label, len(rows))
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
            f"{label}: cancelled send must NOT report PGRES_TUPLES_OK: {obs}"
        )
        assert obs["status"] != PGRES_SINGLE_TUPLE, (
            f"{label}: cancelled send must NOT emit post-barrier DataRow: {obs}"
        )
        assert_fatal_error(obs, "57014", f"{label}:cancel_57014")
        saw_57014 = True
    assert saw_57014, f"{label}: expected PGRES_FATAL_ERROR(57014) after PQcancel"


def run_protocol_suite(
    pq: LibpqClient,
    full_proto_fn: Any,
    pq_socket_fn: Any,
    set_single_row_fn: Any,
    send_prepared_fn: Any,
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
    update_simple_cancel_sql = f"UPDATE public.{table} SET v = 311 WHERE id = 1"
    update_ext_cancel_sql = f"UPDATE public.{table} SET v = 312 WHERE id = 1"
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

        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_a, sample_sql)),
            f"{protocol}:baseline_a",
        )
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:baseline_b",
        )

        # ------------------------------------------------------------------
        # 1. Simple Q normal control through post-complete-DataRow barrier.
        # ------------------------------------------------------------------
        checkpoint("arm_normal_simple", protocol, pid_a, pid_b)
        assert int(pq.PQsendQuery(conn_a, large_sql.encode("utf-8"))) == 1
        assert int(set_single_row_fn(conn_a)) == 1
        prefix_rows = read_single_row_prefix(
            pq, conn_a, BARRIER_ROWS, f"{protocol}:normal_simple"
        )
        assert_prefix_rows(prefix_rows, "10", f"{protocol}:normal_simple_prefix")

        checkpoint("wait_normal_simple", protocol, pid_a, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_during_normal_simple",
        )
        checkpoint("release_normal_simple", protocol, pid_a)

        all_rows = list(prefix_rows)
        saw_tuples_ok = False
        while True:
            res = pq.PQgetResult(conn_a)
            if not res:
                break
            obs = observe(pq, res)
            if obs["status"] == PGRES_SINGLE_TUPLE:
                assert len(obs["rows_text"]) == 1
                all_rows.append(obs["rows_text"][0])
            else:
                assert obs["status"] == PGRES_TUPLES_OK, (
                    f"{protocol}:normal_simple_tail",
                    obs,
                )
                assert obs["command"] == f"SELECT {TOTAL_ROWS}", (
                    f"{protocol}:normal_simple_cmd",
                    obs,
                )
                assert obs["rows_text"] == []
                saw_tuples_ok = True
        assert saw_tuples_ok, f"{protocol}: missing final PGRES_TUPLES_OK"
        assert len(all_rows) == TOTAL_ROWS, (protocol, len(all_rows))
        actual_digest = canonical_rows_digest_hex(all_rows)
        assert actual_digest == expected_digest, (
            f"{protocol}: normal_simple digest mismatch: {actual_digest} != {expected_digest}"
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE
        checkpoint("after_normal_simple", protocol, pid_a, pid_b)
        records.append(
            {
                "case_id": f"libpq_{protocol}_simple_single_row_normal_control",
                "rows": TOTAL_ROWS,
                "digest_sha256": actual_digest,
            }
        )

        # ------------------------------------------------------------------
        # 2. Simple Q explicit-tx dirty write + post-complete-DataRow PQcancel.
        # ------------------------------------------------------------------
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")),
            "BEGIN",
            f"{protocol}:simple_cancel_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, update_simple_cancel_sql)),
            "UPDATE 1",
            f"{protocol}:simple_cancel_dirty",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS

        checkpoint("arm_simple_cancel", protocol, pid_a, pid_b)
        assert int(pq.PQsendQuery(conn_a, large_sql.encode("utf-8"))) == 1
        assert int(set_single_row_fn(conn_a)) == 1
        prefix_dirty = read_single_row_prefix(
            pq, conn_a, BARRIER_ROWS, f"{protocol}:simple_cancel"
        )
        assert_prefix_rows(prefix_dirty, "311", f"{protocol}:simple_cancel_prefix")

        checkpoint("wait_simple_cancel", protocol, pid_a, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_during_simple_cancel",
        )
        cancel_obj = pq.PQgetCancel(conn_a)
        assert cancel_obj, f"{protocol}: PQgetCancel returned NULL"
        try:
            errbuf = c.create_string_buffer(256)
            assert bool(pq.PQcancel(cancel_obj, errbuf, len(errbuf))), (
                f"{protocol}: PQcancel failed: {errbuf.value!r}"
            )
        finally:
            pq.PQfreeCancel(cancel_obj)

        drain_results_expect_cancel_57014(
            pq, conn_a, f"{protocol}:simple_cancel"
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR
        checkpoint("after_simple_cancel", protocol, pid_a, pid_b)

        # Aborted tx rejects follow-up SELECT with 25P02; ROLLBACK restores IDLE.
        assert_fatal_error(
            observe(pq, pq.exec_simple(conn_a, sample_sql)),
            "25P02",
            f"{protocol}:simple_aborted_25p02",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:simple_cancel_rollback",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE
        checkpoint("after_simple_cancel_rollback", protocol, pid_a, pid_b)

        # Recovery round: full 48-row query succeeds intact; B verifies S0 & lock release.
        obs_rec = observe(pq, pq.exec_simple(conn_a, large_sql))
        assert obs_rec["status"] == PGRES_TUPLES_OK, (
            f"{protocol}:simple_recovery",
            obs_rec,
        )
        assert obs_rec["command"] == f"SELECT {TOTAL_ROWS}"
        assert_large_fields(obs_rec["fields"], f"{protocol}:simple_recovery_fields")
        assert canonical_rows_digest_hex(obs_rec["rows_text"]) == expected_digest
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_after_simple_cancel_s0",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "BEGIN")),
            "BEGIN",
            f"{protocol}:b_simple_lock_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, update_lock_probe_sql)),
            "UPDATE 1",
            f"{protocol}:b_simple_lock_upd",
            expected_tuples="1",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:b_simple_lock_rollback",
        )
        records.append(
            {
                "case_id": f"libpq_{protocol}_simple_post_row_pqcancel_57014_recovery",
                "prefix_rows": BARRIER_ROWS,
                "sqlstate": "57014",
                "aborted_followup_sqlstate": "25P02",
            }
        )

        # ------------------------------------------------------------------
        # 3. Extended Query (PQprepare + PQsendQueryPrepared) explicit-tx
        #    dirty write + post-complete-DataRow PQcancel + recovery round.
        # ------------------------------------------------------------------
        stmt_name = f"s_l31_{protocol.replace('.', '_')}"
        assert_command_ok(
            observe(pq, pq.prepare(conn_a, stmt_name, large_sql)),
            "",
            f"{protocol}:ext_prepare",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "BEGIN")),
            "BEGIN",
            f"{protocol}:ext_cancel_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, update_ext_cancel_sql)),
            "UPDATE 1",
            f"{protocol}:ext_cancel_dirty",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_INTRANS

        checkpoint("arm_ext_cancel", protocol, pid_a, pid_b)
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
            pq, conn_a, BARRIER_ROWS, f"{protocol}:ext_cancel"
        )
        assert_prefix_rows(ext_prefix, "312", f"{protocol}:ext_cancel_prefix")

        checkpoint("wait_ext_cancel", protocol, pid_a, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_during_ext_cancel",
        )
        cancel_obj = pq.PQgetCancel(conn_a)
        assert cancel_obj, f"{protocol}: ext PQgetCancel returned NULL"
        try:
            errbuf = c.create_string_buffer(256)
            assert bool(pq.PQcancel(cancel_obj, errbuf, len(errbuf))), (
                f"{protocol}: ext PQcancel failed: {errbuf.value!r}"
            )
        finally:
            pq.PQfreeCancel(cancel_obj)

        drain_results_expect_cancel_57014(pq, conn_a, f"{protocol}:ext_cancel")
        assert pq.transaction_status(conn_a) == PQTRANS_INERROR
        checkpoint("after_ext_cancel", protocol, pid_a, pid_b)

        assert_fatal_error(
            observe(pq, pq.exec_simple(conn_a, sample_sql)),
            "25P02",
            f"{protocol}:ext_aborted_25p02",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:ext_cancel_rollback",
        )
        assert pq.transaction_status(conn_a) == PQTRANS_IDLE
        checkpoint("after_ext_cancel_rollback", protocol, pid_a, pid_b)

        obs_ext_rec = observe(pq, pq.exec_prepared(conn_a, stmt_name))
        assert obs_ext_rec["status"] == PGRES_TUPLES_OK, (
            f"{protocol}:ext_recovery",
            obs_ext_rec,
        )
        assert obs_ext_rec["command"] == f"SELECT {TOTAL_ROWS}"
        assert_large_fields(obs_ext_rec["fields"], f"{protocol}:ext_recovery_fields")
        assert canonical_rows_digest_hex(obs_ext_rec["rows_text"]) == expected_digest
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_a, f"DEALLOCATE {stmt_name}")),
            "DEALLOCATE",
            f"{protocol}:ext_deallocate",
        )
        records.append(
            {
                "case_id": f"libpq_{protocol}_ext_prepared_post_row_pqcancel_57014_recovery",
                "prefix_rows": BARRIER_ROWS,
                "sqlstate": "57014",
                "aborted_followup_sqlstate": "25P02",
            }
        )

        # ------------------------------------------------------------------
        # 4. Simple Q explicit-tx dirty write + post-complete-DataRow peer EOF.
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
            f"{protocol}:eof_dirty",
            expected_tuples="1",
        )
        assert pq.transaction_status(conn_eof) == PQTRANS_INTRANS

        checkpoint("arm_eof", protocol, pid_eof, pid_b)
        assert int(pq.PQsendQuery(conn_eof, large_sql.encode("utf-8"))) == 1
        assert int(set_single_row_fn(conn_eof)) == 1
        eof_prefix = read_single_row_prefix(
            pq, conn_eof, BARRIER_ROWS, f"{protocol}:eof_prefix"
        )
        assert_prefix_rows(eof_prefix, "322", f"{protocol}:eof_prefix_vals")

        checkpoint("wait_eof", protocol, pid_eof, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_during_eof",
        )
        fd = int(pq_socket_fn(conn_eof))
        assert fd >= 0, f"{protocol}: invalid PQsocket fd={fd}"
        rc = int(libc_shutdown(fd, pysocket.SHUT_RDWR))
        assert rc == 0, f"{protocol}: shutdown(SHUT_RDWR) failed rc={rc}"

        while True:
            res = pq.PQgetResult(conn_eof)
            if not res:
                break
            obs = observe(pq, res)
            assert obs["status"] != PGRES_TUPLES_OK, (
                f"{protocol}: EOF send must NOT report PGRES_TUPLES_OK: {obs}"
            )
            assert obs["status"] != PGRES_SINGLE_TUPLE, (
                f"{protocol}: EOF send must NOT emit post-barrier DataRow: {obs}"
            )
        pq.finish(conn_eof)
        conn_eof = None

        checkpoint("after_eof", protocol, pid_eof, pid_b)
        assert_sample_s0(
            observe(pq, pq.exec_simple(conn_b, sample_sql)),
            f"{protocol}:b_after_eof_s0",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "BEGIN")),
            "BEGIN",
            f"{protocol}:b_eof_lock_begin",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, update_lock_probe_sql)),
            "UPDATE 1",
            f"{protocol}:b_eof_lock_upd",
            expected_tuples="1",
        )
        assert_command_ok(
            observe(pq, pq.exec_simple(conn_b, "ROLLBACK")),
            "ROLLBACK",
            f"{protocol}:b_eof_lock_rollback",
        )
        records.append(
            {
                "case_id": f"libpq_{protocol}_simple_post_row_eof_disconnect_rollback",
                "prefix_rows": BARRIER_ROWS,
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
            "usage: pg_lifecycle_31.py <pg_port> <database> <table> <expected_digest_sha256>"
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
    print(f"PG_LIFECYCLE_31_SUMMARY {json.dumps(summary)}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
