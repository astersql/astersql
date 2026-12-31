# Copyright 2026 AsterSQL.
"""Task 21 (pg_lifecycle_21): Real libpq 18 pipeline in-flight budget probe.

Exercises PostgreSQL 18 libpq pipeline mode (`PQenterPipelineMode`,
`PQsendQueryPrepared`, `PQpipelineSync`, `PQexitPipelineMode`) across both
protocol 3.0 and protocol 3.2 with non-blocking interleaved flush/drain so
multi-megabyte pipelines never deadlock on kernel socket buffers:
  1. Legal pipeline near command budget (`80x PQsendQueryPrepared` = 241 wire
     frames including Sync <= 256) with real values, NULL, empty string, and
     UTF-8 multibyte text.
  2. Cumulative command-count overflow (`90x PQsendQueryPrepared`: 89 reads +
     1 queued INSERT write suffix = 271 wire frames > 256) -> exact `54000`
     (`pipeline in-flight command count exceeds`), queued write suffix yields
     `PGRES_PIPELINE_ABORTED`, Sync recovers cleanly.
  3. Cumulative wire-byte overflow (`70x PQsendQueryPrepared`: 69 reads of
     ~32 KiB each + 1 queued INSERT write suffix, total > 2 MiB while command
     count 211 <= 256) -> exact `54000` (`pipeline in-flight byte volume
     exceeds`), queued write suffix yields `PGRES_PIPELINE_ABORTED`, Sync
     recovers cleanly.
  4. Multi-segment Sync reset & post-error recovery on the SAME connection:
     6 consecutive legal Sync-bounded pipelines of ~512 KiB each (> 3 MiB
     cumulative lifetime bytes > 2 MiB budget) all succeed with zero errors.

Usage:
    python3 -E pg_lifecycle_21.py <pg_port> <database> <probe_table>
"""
from __future__ import annotations

import ctypes as c
import ctypes.util
import json
import os
from pathlib import Path
import select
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
    LibpqClient,
)

PGRES_PIPELINE_SYNC = 10
PGRES_PIPELINE_ABORTED = 11
PG_DIAG_SQLSTATE = ord("C")
PG_DIAG_MESSAGE_PRIMARY = ord("M")
OID_INT4 = 23
OID_TEXT = 25
SENTINEL_SECRET = "PG21_LIBPQ_SECRET_DO_NOT_LEAK"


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
    parts = ["PG_LIFECYCLE_21_CP", name] + [str(arg) for arg in args]
    print(" ".join(parts), flush=True)
    line = sys.stdin.readline()
    assert line.strip() == "continue", (
        f"unexpected checkpoint reply for {name}: {line!r}"
    )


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


def decode_error_field(pq: LibpqClient, res: Any, code: int) -> str:
    raw = pq.PQresultErrorField(res, code)
    if not raw:
        return ""
    return raw.decode("utf-8", errors="replace")


class PipelineLibpq:
    def __init__(self, pq: LibpqClient) -> None:
        self.pq = pq
        lib = pq._lib

        def bind(name: str, restype: Any, *argtypes: Any) -> Any:
            fn = getattr(lib, name)
            fn.restype = restype
            fn.argtypes = argtypes
            return fn

        p = c.c_void_p
        i = c.c_int
        s = c.c_char_p

        self.full_proto = bind("PQfullProtocolVersion", i, p)
        self.socket_fd = bind("PQsocket", i, p)
        self.set_nonblocking = bind("PQsetnonblocking", i, p, i)
        self.consume_input = bind("PQconsumeInput", i, p)
        self.is_busy = bind("PQisBusy", i, p)
        self.enter_pipeline = bind("PQenterPipelineMode", i, p)
        self.exit_pipeline = bind("PQexitPipelineMode", i, p)
        self.pipeline_sync = bind("PQpipelineSync", i, p)
        self.send_prepared = bind(
            "PQsendQueryPrepared",
            i,
            p,
            s,
            i,
            c.POINTER(c.c_void_p),
            c.POINTER(i),
            c.POINTER(i),
            i,
        )

    def connect(self, port: int, database: str, protocol: str) -> Any:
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
        conn = self.pq.connect_params(keys, vals)
        assert conn and self.pq.status(conn) == CONNECTION_OK, (
            f"protocol {protocol}: PG connect failed: "
            f"{self.pq.error_message(conn) if conn else 'NULL'}"
        )
        expected_full = {"3.0": 30000, "3.2": 30002}[protocol]
        actual_full = int(self.full_proto(conn))
        assert actual_full == expected_full, (
            f"protocol {protocol}: expected PQfullProtocolVersion={expected_full}, got {actual_full}"
        )
        assert self.pq.transaction_status(conn) == PQTRANS_IDLE
        return conn

    def run_pipeline_batch(
        self,
        conn: Any,
        items: list[tuple[bytes, list[str | None]]],
        label: str,
    ) -> list[dict[str, Any]]:
        """Send all items in non-blocking libpq pipeline mode, end with Sync, and drain."""
        pq = self.pq
        fd = int(self.socket_fd(conn))
        assert fd >= 0, f"{label}: invalid socket fd"
        assert int(self.set_nonblocking(conn, 1)) == 0, (
            f"{label}: PQsetnonblocking(1) failed: {pq.error_message(conn)}"
        )
        entered = False
        results: list[dict[str, Any]] = []
        sent_queries = 0
        need_null = False
        sync_seen = False

        def record_result(res: Any) -> bool:
            nonlocal need_null
            status = int(pq.PQresultStatus(res))
            if status == PGRES_PIPELINE_SYNC:
                need_null = False
                return True
            entry: dict[str, Any] = {"status": status}
            if status == PGRES_TUPLES_OK:
                entry["rows"] = extract_text_rows(pq, res)
                need_null = True
            elif status == PGRES_COMMAND_OK:
                need_null = True
            elif status == PGRES_FATAL_ERROR:
                entry["sqlstate"] = decode_error_field(pq, res, PG_DIAG_SQLSTATE)
                entry["message"] = decode_error_field(
                    pq, res, PG_DIAG_MESSAGE_PRIMARY
                )
                need_null = True
            else:
                # PGRES_PIPELINE_ABORTED may or may not be followed by a NULL
                # separator; never stall waiting for one.
                need_null = False
            results.append(entry)
            return False

        def drain_ready(allow_sync: bool) -> None:
            nonlocal need_null, sync_seen
            assert int(self.consume_input(conn)) == 1, (
                f"{label}: PQconsumeInput failed: {pq.error_message(conn)}"
            )
            null_streak = 0
            while not sync_seen and (
                len(results) < sent_queries or need_null or allow_sync
            ):
                if int(self.is_busy(conn)) != 0:
                    break
                res = pq.PQgetResult(conn)
                if not res:
                    need_null = False
                    null_streak += 1
                    if null_streak >= 4 or (
                        not allow_sync and len(results) >= sent_queries
                    ):
                        break
                    continue
                null_streak = 0
                try:
                    if record_result(res):
                        sync_seen = True
                        break
                finally:
                    pq.PQclear(res)

        try:
            assert int(self.enter_pipeline(conn)) == 1, (
                f"{label}: PQenterPipelineMode failed: {pq.error_message(conn)}"
            )
            entered = True

            for idx, (stmt_name, params) in enumerate(items):
                fmts = [0] * len(params)
                n, val_ptrs, len_arr, fmt_arr, _keep = pq._pack_params(
                    params, None, fmts
                )
                sent = int(
                    self.send_prepared(
                        conn, stmt_name, n, val_ptrs, len_arr, fmt_arr, 0
                    )
                )
                assert sent == 1, (
                    f"{label}: PQsendQueryPrepared[{idx}] failed: {pq.error_message(conn)}"
                )
                sent_queries += 1

                # Keep socket buffers flowing so >2 MiB pipelines never deadlock.
                while True:
                    flushed = int(pq.PQflush(conn))
                    assert flushed != -1, (
                        f"{label}: PQflush failed while sending[{idx}]: {pq.error_message(conn)}"
                    )
                    if flushed == 0:
                        break
                    rlist, _, _ = select.select([fd], [fd], [], 0.05)
                    if rlist:
                        drain_ready(allow_sync=False)

            assert int(self.pipeline_sync(conn)) == 1, (
                f"{label}: PQpipelineSync failed: {pq.error_message(conn)}"
            )

            while not sync_seen:
                flushed = int(pq.PQflush(conn))
                assert flushed != -1, (
                    f"{label}: PQflush failed awaiting sync: {pq.error_message(conn)}"
                )
                wlist = [fd] if flushed == 1 else []
                rlist, _, _ = select.select([fd], wlist, [], 0.05)
                if rlist or int(self.is_busy(conn)) == 0:
                    drain_ready(allow_sync=True)
        finally:
            if entered:
                rc = int(self.exit_pipeline(conn))
                assert rc == 1, (
                    f"{label}: PQexitPipelineMode failed ({rc}): {pq.error_message(conn)}"
                )
            assert int(self.set_nonblocking(conn, 0)) == 0, (
                f"{label}: PQsetnonblocking(0) failed: {pq.error_message(conn)}"
            )

        assert sync_seen and len(results) == len(items), (
            f"{label}: expected {len(items)} results before Sync, got {len(results)}"
        )
        assert pq.transaction_status(conn) == PQTRANS_IDLE, (
            f"{label}: expected PQTRANS_IDLE after Sync, got {pq.transaction_status(conn)}"
        )
        return results


def run_protocol_suite(
    pl: PipelineLibpq,
    port: int,
    database: str,
    probe_table: str,
    protocol: str,
    summary_cases: list[dict[str, Any]],
) -> None:
    pq = pl.pq
    conn = None
    try:
        conn = pl.connect(port, database, protocol)

        # Prepare read and write statements used by pipeline batches.
        sel_oids = (c.c_uint * 2)(OID_TEXT, OID_INT4)
        res = pq.PQprepare(
            conn, b"s_lpq21_sel", b"SELECT $1::text AS v, $2::int4 AS n", 2, sel_oids
        )
        try:
            assert res and int(pq.PQresultStatus(res)) == PGRES_COMMAND_OK, (
                protocol,
                pq.error_message(conn),
            )
        finally:
            if res:
                pq.PQclear(res)

        ins_oids = (c.c_uint * 3)(OID_INT4, OID_INT4, OID_TEXT)
        ins_sql = (
            f"INSERT INTO public.{probe_table} (id, n, body) VALUES ($1, $2, $3)"
        ).encode("utf-8")
        res = pq.PQprepare(conn, b"s_lpq21_ins", ins_sql, 3, ins_oids)
        try:
            assert res and int(pq.PQresultStatus(res)) == PGRES_COMMAND_OK, (
                protocol,
                pq.error_message(conn),
            )
        finally:
            if res:
                pq.PQclear(res)

        # Case 1: Legal pipeline near command budget (80 items = 241 wire frames <= 256).
        label = f"libpq_{protocol}_legal_near_cmd_limit"
        checkpoint("before_case", label)
        legal_items: list[tuple[bytes, list[str | None]]] = []
        for idx in range(80):
            if idx == 0:
                legal_items.append((b"s_lpq21_sel", [None, None]))
            elif idx == 1:
                legal_items.append((b"s_lpq21_sel", ["", "0"]))
            elif idx == 2:
                legal_items.append((b"s_lpq21_sel", ["中文-café-😀", "-7"]))
            else:
                legal_items.append((b"s_lpq21_sel", [f"ok-{idx:03d}", str(idx)]))
        legal_res = pl.run_pipeline_batch(conn, legal_items, label)
        assert len(legal_res) == 80, (label, len(legal_res))
        for idx, item_res in enumerate(legal_res):
            assert item_res["status"] == PGRES_TUPLES_OK, (label, idx, item_res)
            exp_v = legal_items[idx][1][0]
            exp_n = legal_items[idx][1][1]
            expected_row = [
                None if exp_v is None else exp_v.encode("utf-8"),
                None if exp_n is None else exp_n.encode("utf-8"),
            ]
            assert item_res["rows"] == [expected_row], (label, idx)
        summary_cases.append({"case_id": label, "items": 80, "ok": 80})
        checkpoint("after_legal", label)

        # Case 2: Command-count overflow (89 reads + 1 queued write suffix = 271 frames > 256).
        label = f"libpq_{protocol}_cmd_overflow_with_write_suffix"
        checkpoint("before_case", label)
        cmd_items: list[tuple[bytes, list[str | None]]] = [
            (b"s_lpq21_sel", [f"c-{idx:03d}", str(idx)]) for idx in range(89)
        ]
        cmd_items.append((b"s_lpq21_ins", ["981", "81", SENTINEL_SECRET]))
        cmd_res = pl.run_pipeline_batch(conn, cmd_items, label)
        assert len(cmd_res) == 90, (label, len(cmd_res))
        fatal_indices = [
            i for i, r in enumerate(cmd_res) if r["status"] == PGRES_FATAL_ERROR
        ]
        aborted_indices = [
            i for i, r in enumerate(cmd_res) if r["status"] == PGRES_PIPELINE_ABORTED
        ]
        assert len(fatal_indices) == 1, (label, fatal_indices)
        err_idx = fatal_indices[0]
        assert 1 <= err_idx < 89, (label, err_idx)
        assert cmd_res[err_idx]["sqlstate"] == "54000", (label, cmd_res[err_idx])
        assert (
            "pipeline in-flight command count exceeds" in cmd_res[err_idx]["message"]
        ), (label, cmd_res[err_idx])
        assert SENTINEL_SECRET not in cmd_res[err_idx]["message"], (
            label,
            cmd_res[err_idx],
        )
        for i in range(err_idx):
            assert cmd_res[i]["status"] == PGRES_TUPLES_OK, (label, i)
            assert cmd_res[i]["rows"] == [[f"c-{i:03d}".encode("utf-8"), str(i).encode("utf-8")]]
        assert aborted_indices == list(range(err_idx + 1, 90)), (
            label,
            err_idx,
            aborted_indices,
        )
        assert cmd_res[89]["status"] == PGRES_PIPELINE_ABORTED, (
            label,
            "write suffix must be aborted",
        )
        summary_cases.append(
            {
                "case_id": label,
                "error_index": err_idx,
                "aborted_count": len(aborted_indices),
            }
        )
        checkpoint("after_cmd_overflow", label)

        # Case 3: Cumulative byte overflow (69 x 32 KiB reads + 1 queued write suffix > 2 MiB,
        #         while total frames 70 * 3 + 1 = 211 <= 256).
        label = f"libpq_{protocol}_bytes_overflow_with_write_suffix"
        checkpoint("before_case", label)
        chunk_32k = "B" * 32768
        byte_items: list[tuple[bytes, list[str | None]]] = [
            (b"s_lpq21_sel", [f"b-{idx:02d}-{chunk_32k}", str(idx)])
            for idx in range(69)
        ]
        byte_items.append((b"s_lpq21_ins", ["982", "82", SENTINEL_SECRET]))
        byte_res = pl.run_pipeline_batch(conn, byte_items, label)
        assert len(byte_res) == 70, (label, len(byte_res))
        fatal_indices = [
            i for i, r in enumerate(byte_res) if r["status"] == PGRES_FATAL_ERROR
        ]
        aborted_indices = [
            i for i, r in enumerate(byte_res) if r["status"] == PGRES_PIPELINE_ABORTED
        ]
        assert len(fatal_indices) == 1, (label, fatal_indices)
        err_idx = fatal_indices[0]
        assert 1 <= err_idx < 69, (label, err_idx)
        assert byte_res[err_idx]["sqlstate"] == "54000", (label, byte_res[err_idx])
        assert (
            "pipeline in-flight byte volume exceeds" in byte_res[err_idx]["message"]
        ), (label, byte_res[err_idx])
        assert SENTINEL_SECRET not in byte_res[err_idx]["message"], (
            label,
            byte_res[err_idx],
        )
        for i in range(err_idx):
            assert byte_res[i]["status"] == PGRES_TUPLES_OK, (label, i)
            assert byte_res[i]["rows"] == [
                [byte_items[i][1][0].encode("utf-8"), str(i).encode("utf-8")]
            ]
        assert aborted_indices == list(range(err_idx + 1, 70)), (
            label,
            err_idx,
            aborted_indices,
        )
        assert byte_res[69]["status"] == PGRES_PIPELINE_ABORTED, (
            label,
            "write suffix must be aborted",
        )
        summary_cases.append(
            {
                "case_id": label,
                "error_index": err_idx,
                "aborted_count": len(aborted_indices),
            }
        )
        checkpoint("after_bytes_overflow", label)

        # Case 4: Multi-segment Sync reset on the SAME connection (> 3 MiB lifetime > 2 MiB budget).
        label = f"libpq_{protocol}_sync_resets_lifetime_bytes"
        checkpoint("before_case", label)
        seg_payload = "S" * 32768
        for seg in range(6):
            seg_items: list[tuple[bytes, list[str | None]]] = [
                (b"s_lpq21_sel", [f"seg{seg}-{idx:02d}-{seg_payload}", str(idx)])
                for idx in range(16)
            ]
            seg_res = pl.run_pipeline_batch(conn, seg_items, f"{label}_seg{seg}")
            assert len(seg_res) == 16
            for idx, r in enumerate(seg_res):
                assert r["status"] == PGRES_TUPLES_OK, (label, seg, idx, r)
                assert r["rows"] == [
                    [seg_items[idx][1][0].encode("utf-8"), str(idx).encode("utf-8")]
                ]
        summary_cases.append({"case_id": label, "segments": 6, "items_per_segment": 16})
        checkpoint("after_sync_reset", label)

        for stmt in ("s_lpq21_sel", "s_lpq21_ins"):
            res = pq.PQexec(conn, f"DEALLOCATE {stmt}".encode("utf-8"))
            try:
                assert res and int(pq.PQresultStatus(res)) == PGRES_COMMAND_OK, (
                    protocol,
                    stmt,
                    pq.error_message(conn),
                )
            finally:
                if res:
                    pq.PQclear(res)
    finally:
        if conn:
            pq.finish(conn)
    checkpoint("after_proto_close", protocol)


def main() -> None:
    assert len(sys.argv) == 4, (
        "usage: pg_lifecycle_21.py <pg_port> <database> <probe_table>"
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

    pl = PipelineLibpq(pq)
    summary_cases: list[dict[str, Any]] = []
    for protocol in ("3.0", "3.2"):
        run_protocol_suite(pl, port, database, probe_table, protocol, summary_cases)

    summary = {
        "libpq_library": library,
        "libpq_version": libpq_ver,
        "cases": len(summary_cases),
        "details": summary_cases,
    }
    print("PG_LIFECYCLE_21_SUMMARY " + json.dumps(summary, sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
