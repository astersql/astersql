# Copyright 2026 AsterSQL.
"""Task 24: Dual-entry coexistence acceptance during active PG query cancellation.

Consumes AsterSQL's deterministic COPY OUT barriers from task 18:
  - `materialize`: `CopyOutBarrierPoint::ActiveReadBeforeFirstBatch`
  - `after_row`: `CopyOutBarrierPoint::AfterRowEmitted { after_rows: 5 }`
  - `blocked_send`: `CopyOutWriteBlockGuard(CopyOutWriteBlockMode::CleanBoundary)`
across both `autocommit` and `explicit_tx` (`BEGIN; UPDATE public.t SET v = 14;
COPY public.bulk_cancel TO STDOUT`), issuing real libpq `PQgetCancel`/`PQcancel`
over an independent cancel connection while ONE persistent MySQL connection `M`
reads `D.t_null` (COM_QUERY + COM_STMT), `D.t` (= 10), and `E.t` (= 90) before,
strictly inside the active barrier window, and after cancellation + resource
reclaim.

Strictly separates three independent facts per scenario:
  1. `cancel_dispatched` (PQcancel sent over an independent TCP connection; no
     cancel_key logged),
  2. `cancel_hit` (main PG request receives PGRES_FATAL_ERROR SQLSTATE 57014
     without fake CopyDone/CommandComplete; any PGRES_COMMAND_OK completion race
     is recorded separately and fails the scenario),
  3. `reclaimed` (all PG results drained, PGcancel freed, worker thread joined,
     connections closed, and Rust server resources/guards returned to baseline
     within the frozen reclaim deadline).

COPY OUT cancellation findings are NOT extrapolated to ordinary SELECT barriers.
"""
from __future__ import annotations

import ctypes as c
import os
import sys
import threading
import time
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg20_coexist_common import (  # noqa: E402
    MYSQL_TYPE_LONG,
    MYSQL_TYPE_STRING,
    MYSQL_TYPE_VAR_STRING,
    MYSQL_TYPE_VARCHAR,
    OID_INT4,
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    CoexistHarness,
    LibpqClient,
    MysqlWireClient,
    mysql_col_meta,
    observe,
    parse_coexist_args,
    pg_field_meta,
    redact_text,
)

PGRES_COPY_OUT = 3
_MYSQL_STR_TYPES = {MYSQL_TYPE_VARCHAR, MYSQL_TYPE_VAR_STRING, MYSQL_TYPE_STRING}
_CAPABILITY = "WIRE-LIFECYCLE+DIALECT-IDENTITY-COEXIST"
_MYSQL_COL_KEYS = (
    "catalog",
    "schema",
    "table",
    "org_table",
    "name",
    "org_name",
    "type_code",
    "flags",
    "charset",
    "length",
    "decimals",
)


def now_ms() -> int:
    return int(time.time() * 1000)


def bind_copy_out_libpq(pq: LibpqClient) -> tuple[Any, Any]:
    lib = pq._lib
    pq_get_copy_data = getattr(lib, "PQgetCopyData")
    pq_get_copy_data.restype = c.c_int
    pq_get_copy_data.argtypes = [c.c_void_p, c.POINTER(c.c_void_p), c.c_int]

    pq_freemem = getattr(lib, "PQfreemem")
    pq_freemem.restype = None
    pq_freemem.argtypes = [c.c_void_p]
    return pq_get_copy_data, pq_freemem


def verify_mysql_t_null_columns(
    h: CoexistHarness, columns: list[dict[str, Any]], context: str
) -> list[dict[str, Any]]:
    h.check(
        len(columns) == 3,
        f"[{context}] expected 3 columns for D.t_null, got {columns!r}",
    )
    h.check(
        [col["name"] for col in columns] == ["id", "v", "note"],
        f"[{context}] unexpected D.t_null column names: {columns!r}",
    )
    h.check(
        columns[0]["type_code"] == MYSQL_TYPE_LONG,
        f"[{context}] D.t_null.id type_code mismatch: {columns[0]!r}",
    )
    h.check(
        columns[1]["type_code"] == MYSQL_TYPE_LONG,
        f"[{context}] D.t_null.v type_code mismatch: {columns[1]!r}",
    )
    h.check(
        columns[2]["type_code"] in _MYSQL_STR_TYPES,
        f"[{context}] D.t_null.note type_code mismatch: {columns[2]!r}",
    )
    for col in columns:
        for key in _MYSQL_COL_KEYS:
            h.check(
                key in col,
                f"[{context}] missing ColumnDefinition41 field {key} in {col!r}",
            )
    return columns


class PersistentMysqlProbe:
    """Tracks ONE persistent MySQL connection M across all phases without reconnect."""

    def __init__(
        self,
        h: CoexistHarness,
        m_conn: MysqlWireClient,
        deadline_ms: int,
    ) -> None:
        self.h = h
        self.conn = m_conn
        self.initial_connection_id = int(m_conn.connection_id)
        self.deadline_ms = int(deadline_ms)
        self.query_count = 0
        self.error_count = 0

    def _assert_same_conn(self, phase: str) -> None:
        self.h.check(
            int(self.conn.connection_id) == self.initial_connection_id,
            f"[{phase}] MySQL M connection_id drifted: initial={self.initial_connection_id}, "
            f"current={self.conn.connection_id}",
        )
        self.h.check(
            self.error_count == 0,
            f"[{phase}] persistent MySQL M error_count must be 0, got {self.error_count}",
        )

    def read_t_null(self, phase: str) -> dict[str, Any]:
        self._assert_same_conn(phase)
        sql = f"SELECT id, v, note FROM `{self.h.db_d}`.`t_null` ORDER BY id"
        start_ts = now_ms()
        t0 = time.perf_counter()
        res = self.conn.query(sql)
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 3)
        end_ts = now_ms()
        self.query_count += 1
        if not res["ok"]:
            self.error_count += 1
        self.h.check(res["ok"], f"[{phase}] MySQL COM_QUERY D.t_null failed: {res!r}")
        self.h.check(
            res["rows"] == [["1", "10", None]],
            f"[{phase}] D.t_null rows mismatch: {res!r}",
        )
        cols = verify_mysql_t_null_columns(self.h, mysql_col_meta(res), phase)
        within_deadline = elapsed_ms <= self.deadline_ms
        self.h.check(
            within_deadline,
            f"[{phase}] MySQL D.t_null read exceeded deadline {self.deadline_ms}ms: {elapsed_ms}ms",
        )
        return {
            "phase": phase,
            "path": "COM_QUERY",
            "sql": sql,
            "connection_id": self.conn.connection_id,
            "error_count": self.error_count,
            "start_ts_ms": start_ts,
            "end_ts_ms": end_ts,
            "elapsed_ms": elapsed_ms,
            "deadline_ms": self.deadline_ms,
            "within_deadline": within_deadline,
            "rows": res["rows"],
            "row_count": len(res["rows"]),
            "col_count": len(cols),
            "columns": cols,
            "warnings": res["warnings"],
            "status_flags": res["status_flags"],
        }

    def read_t_null_prepared(self, phase: str) -> dict[str, Any]:
        self._assert_same_conn(phase)
        sql = f"SELECT id, v, note FROM `{self.h.db_d}`.`t_null` WHERE id = ?"
        start_ts = now_ms()
        t0 = time.perf_counter()
        prep = self.conn.stmt_prepare(sql)
        if not prep["ok"]:
            self.error_count += 1
        self.h.check(prep["ok"], f"[{phase}] COM_STMT_PREPARE D.t_null failed: {prep!r}")
        stmt_id = prep["stmt_id"]
        try:
            exec_res = self.conn.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
            elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 3)
            end_ts = now_ms()
            self.query_count += 1
            if not exec_res["ok"]:
                self.error_count += 1
            self.h.check(
                exec_res["ok"], f"[{phase}] COM_STMT_EXECUTE D.t_null failed: {exec_res!r}"
            )
            self.h.check(
                exec_res["rows"] == [["1", "10", None]],
                f"[{phase}] COM_STMT_EXECUTE D.t_null rows mismatch: {exec_res!r}",
            )
            cols = verify_mysql_t_null_columns(self.h, mysql_col_meta(exec_res), phase)
        finally:
            self.conn.stmt_close(stmt_id)
        within_deadline = elapsed_ms <= self.deadline_ms
        self.h.check(
            within_deadline,
            f"[{phase}] MySQL prepared D.t_null exceeded deadline {self.deadline_ms}ms: {elapsed_ms}ms",
        )
        return {
            "phase": phase,
            "path": "COM_STMT",
            "sql": sql,
            "param_values": [1],
            "connection_id": self.conn.connection_id,
            "error_count": self.error_count,
            "start_ts_ms": start_ts,
            "end_ts_ms": end_ts,
            "elapsed_ms": elapsed_ms,
            "deadline_ms": self.deadline_ms,
            "within_deadline": within_deadline,
            "rows": exec_res["rows"],
            "row_count": len(exec_res["rows"]),
            "col_count": len(cols),
            "columns": cols,
            "warnings": exec_res["warnings"],
            "status_flags": exec_res["status_flags"],
        }

    def read_t_ordered(
        self, db_name: str, expected_v: int, phase: str
    ) -> dict[str, Any]:
        self._assert_same_conn(phase)
        sql = f"SELECT id, v FROM `{db_name}`.`t` ORDER BY id"
        start_ts = now_ms()
        t0 = time.perf_counter()
        res = self.conn.query(sql)
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 3)
        end_ts = now_ms()
        self.query_count += 1
        if not res["ok"]:
            self.error_count += 1
        self.h.check(res["ok"], f"[{phase}] MySQL read {db_name}.t failed: {res!r}")
        self.h.check(
            res["rows"] == [["1", str(expected_v)]],
            f"[{phase}] MySQL {db_name}.t expected [['1', '{expected_v}']], got {res['rows']!r}",
        )
        cols = mysql_col_meta(res)
        self.h.check(
            [c["name"] for c in cols] == ["id", "v"],
            f"[{phase}] unexpected {db_name}.t columns: {cols!r}",
        )
        within_deadline = elapsed_ms <= self.deadline_ms
        self.h.check(
            within_deadline,
            f"[{phase}] MySQL {db_name}.t read exceeded deadline {self.deadline_ms}ms: {elapsed_ms}ms",
        )
        return {
            "phase": phase,
            "path": "COM_QUERY",
            "sql": sql,
            "connection_id": self.conn.connection_id,
            "error_count": self.error_count,
            "start_ts_ms": start_ts,
            "end_ts_ms": end_ts,
            "elapsed_ms": elapsed_ms,
            "deadline_ms": self.deadline_ms,
            "within_deadline": within_deadline,
            "rows": res["rows"],
            "row_count": len(res["rows"]),
            "col_count": len(cols),
            "columns": cols,
            "warnings": res["warnings"],
            "status_flags": res["status_flags"],
        }

    def read_window_bundle(self, label: str) -> dict[str, Any]:
        t_null = self.read_t_null(f"{label}_t_null")
        t_null_prep = self.read_t_null_prepared(f"{label}_t_null_prepared")
        d_t = self.read_t_ordered(self.h.db_d, 10, f"{label}_d_t")
        e_t = self.read_t_ordered(self.h.db_e, 90, f"{label}_e_t")
        return {
            "connection_id": self.conn.connection_id,
            "error_count": self.error_count,
            "window_start_ts_ms": t_null["start_ts_ms"],
            "window_end_ts_ms": e_t["end_ts_ms"],
            "d_t_null": t_null,
            "d_t_null_prepared": t_null_prep,
            "d_t": d_t,
            "e_t": e_t,
        }


def select_protocol_params(
    h: CoexistHarness, want_version: str
) -> tuple[str, dict[str, str]]:
    if want_version in ("3.0", "3.2") and h.pq.lib_version() >= 180000:
        return (
            want_version,
            {
                "min_protocol_version": want_version,
                "max_protocol_version": want_version,
            },
        )
    return ("default", {})


def pg_verify_recovery_queries(
    h: CoexistHarness,
    conn: Any,
    stmt_prefix: str,
    context: str,
) -> dict[str, Any]:
    """Run Simple, Extended (PQexecParams), and Prepared (Parse/Describe/Bind/Execute/Sync)."""
    ctx_row = h.pg_exec_ok(conn, "SELECT current_database(), current_schema()")
    h.check(
        ctx_row["rows_text"] == [[h.db_d, "public"]],
        f"[{context}] PG session database/schema drifted: {ctx_row!r}",
    )
    h.check(
        h.pg_tx_status(conn) == "I",
        f"[{context}] PG tx_status must be I, got {h.pg_tx_status(conn)!r}",
    )

    simple = h.pg_read_ordered_rows(conn, "public.t")
    h.check(
        simple["rows_text"] == [["1", "10"]],
        f"[{context}] PG simple SELECT public.t mismatch: {simple!r}",
    )
    h.check(
        simple["tx_status"] == "I",
        f"[{context}] PG simple tx_status must stay I: {simple!r}",
    )

    ext_obs = h.pg_exec_params(
        conn,
        "SELECT id, v FROM public.t WHERE id = $1 ORDER BY id",
        param_types=[OID_INT4],
        param_values=["1"],
        param_formats=[0],
        result_format=0,
    )
    h.check(
        ext_obs["status"] == PGRES_TUPLES_OK,
        f"[{context}] PG PQexecParams failed: {ext_obs!r}",
    )
    h.check(
        ext_obs["rows_text"] == [["1", "10"]],
        f"[{context}] PG PQexecParams rows mismatch: {ext_obs!r}",
    )
    h.check(
        h.pg_tx_status(conn) == "I",
        f"[{context}] PG PQexecParams tx_status must stay I",
    )

    prep_name = f"st_{stmt_prefix}"
    prep_obs = h.pg_prepare(
        conn,
        prep_name,
        "SELECT id, v FROM public.t WHERE id = $1 ORDER BY id",
        param_types=[OID_INT4],
    )
    h.check(
        prep_obs["status"] == PGRES_COMMAND_OK,
        f"[{context}] PG PQprepare failed: {prep_obs!r}",
    )
    desc_obs = h.pg_describe_prepared(conn, prep_name)
    h.check(
        desc_obs["status"] == PGRES_COMMAND_OK,
        f"[{context}] PG PQdescribePrepared failed: {desc_obs!r}",
    )
    exec_prep = h.pg_exec_prepared(
        conn,
        prep_name,
        param_values=["1"],
        param_formats=[0],
        result_format=0,
    )
    h.check(
        exec_prep["status"] == PGRES_TUPLES_OK,
        f"[{context}] PG PQexecPrepared failed: {exec_prep!r}",
    )
    h.check(
        exec_prep["rows_text"] == [["1", "10"]],
        f"[{context}] PG PQexecPrepared rows mismatch: {exec_prep!r}",
    )
    h.pg_exec_ok(conn, f"DEALLOCATE {prep_name}")
    h.check(
        h.pg_tx_status(conn) == "I",
        f"[{context}] PG tx_status after DEALLOCATE must stay I",
    )

    return {
        "current_database": ctx_row["rows_text"][0][0],
        "current_schema": ctx_row["rows_text"][0][1],
        "simple": simple,
        "extended": {
            "rows_text": ext_obs["rows_text"],
            "command": ext_obs["command"],
            "fields": pg_field_meta(ext_obs),
            "tx_status": h.pg_tx_status(conn),
        },
        "prepared": {
            "describe_fields": pg_field_meta(desc_obs),
            "rows_text": exec_prep["rows_text"],
            "command": exec_prep["command"],
            "fields": pg_field_meta(exec_prep),
            "tx_status": h.pg_tx_status(conn),
        },
    }


def verify_bidirectional_identity(
    h: CoexistHarness,
    m_probe: PersistentMysqlProbe,
    m_conn: MysqlWireClient,
) -> dict[str, Any]:
    """Verify public.t <-> D.t bidirectional mapping, catalog metadata, and E.t sentinel."""
    pg_ctx_by_proto: dict[str, dict[str, Any]] = {}
    for proto_label, extra_params in h.protocol_modes():
        conn = h.open_pg(h.db_d, extra_params=extra_params)
        try:
            h.pg_exec_ok(conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            ctx = h.capture_pg_session_context(conn)
            h.check(
                ctx["current_database"] == h.db_d,
                f"[setup:{proto_label}] current_database mismatch: {ctx}",
            )
            h.check(
                ctx["current_schema"] == "public",
                f"[setup:{proto_label}] current_schema mismatch: {ctx}",
            )
            h.check(
                ctx["transaction_isolation"] == "read committed",
                f"[setup:{proto_label}] isolation mismatch: {ctx}",
            )
            h.check(
                ctx["tx_status"] == "I",
                f"[setup:{proto_label}] initial tx_status must be I: {ctx}",
            )
            pg_ctx_by_proto[proto_label] = ctx
        finally:
            h.close_pg(conn)

    pg_conn = h.open_pg(h.db_d)
    try:
        h.pg_exec_ok(pg_conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        cat_obs = h.pg_exec_ok(
            pg_conn,
            "SELECT table_schema, table_name FROM information_schema.tables "
            "WHERE table_name IN ('t', 't_null', 'bulk_cancel') ORDER BY table_name",
        )
        cat_names = [row[1] for row in cat_obs["rows_text"]]
        h.check(
            "t" in cat_names and "t_null" in cat_names and "bulk_cancel" in cat_names,
            f"[setup] catalog missing expected tables: {cat_obs!r}",
        )
        bulk_cnt = h.pg_exec_ok(pg_conn, "SELECT COUNT(*) FROM public.bulk_cancel")
        h.check(
            bulk_cnt["rows_text"] == [["60"]],
            f"[setup] expected 60 rows in public.bulk_cancel, got {bulk_cnt!r}",
        )

        pg_init_rows = h.pg_read_ordered_rows(pg_conn, "public.t")
        h.check(pg_init_rows["rows_text"] == [["1", "10"]], f"[setup] PG init t: {pg_init_rows}")
        m_init_d = m_probe.read_t_ordered(h.db_d, 10, "setup_init_d")
        m_init_e = m_probe.read_t_ordered(h.db_e, 90, "setup_init_e")

        # PG -> MySQL write check (then restored by MySQL -> PG write check).
        upd_pg = h.pg_exec_ok(pg_conn, "UPDATE public.t SET v = 12 WHERE id = 1")
        h.check(upd_pg["command"] == "UPDATE 1", f"[setup] PG bidir UPDATE failed: {upd_pg}")
        m_after_pg = m_probe.read_t_ordered(h.db_d, 12, "setup_bidir_pg_to_mysql")
        m_sentinel_1 = m_probe.read_t_ordered(h.db_e, 90, "setup_bidir_sentinel_1")

        # MySQL -> PG restore to 10.
        upd_my = h.mysql_ok(m_conn, f"UPDATE `{h.db_d}`.`t` SET v = 10 WHERE id = 1")
        h.check(
            upd_my["affected_rows"] == 1,
            f"[setup] MySQL bidir restore UPDATE failed: {upd_my}",
        )
        pg_after_my = h.pg_read_ordered_rows(pg_conn, "public.t")
        h.check(
            pg_after_my["rows_text"] == [["1", "10"]],
            f"[setup] PG read after MySQL restore mismatch: {pg_after_my}",
        )
        m_sentinel_2 = m_probe.read_t_ordered(h.db_e, 90, "setup_bidir_sentinel_2")

        return {
            "pg_session_contexts": pg_ctx_by_proto,
            "catalog_tables": cat_obs["rows_text"],
            "bulk_cancel_row_count": int(bulk_cnt["rows_text"][0][0]),
            "pg_initial_t": pg_init_rows,
            "mysql_initial_d_t": m_init_d,
            "mysql_initial_e_t": m_init_e,
            "bidir_mysql_saw_pg_12": m_after_pg["rows"],
            "bidir_pg_saw_mysql_10": pg_after_my["rows_text"],
            "sentinel_e_checks": [m_sentinel_1["rows"], m_sentinel_2["rows"]],
        }
    finally:
        h.close_pg(pg_conn)


def run_pg_reference_cancel_calibration(
    h: CoexistHarness,
    pg_ref: Any,
    pq_get_copy_data: Any,
    pq_freemem: Any,
) -> dict[str, Any]:
    """Replay real PQgetCancel/PQcancel COPY OUT cancellation on PG reference (dedicated schema)."""
    ref_schema = f"pg20_ref24_{os.getpid()}_{int(time.time() * 1000) % 1000000}"
    ref_obs = h.open_pg_reference_extra()
    h.check(ref_obs is not None, "PG reference extra connection could not be opened")
    h.pg_exec_ok(
        pg_ref, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED"
    )
    h.pg_exec_ok(
        ref_obs, "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED"
    )

    ref_results: dict[str, Any] = {
        "schema": ref_schema,
        "server_version_num": h.reference_info.get("pg", {}).get("server_version_num", ""),
        "modes": {},
        "cleanup_verified": False,
    }
    try:
        h.pg_exec_ok(pg_ref, f"CREATE SCHEMA {ref_schema}")
        h.pg_exec_ok(
            pg_ref,
            f"CREATE TABLE {ref_schema}.t (id INT PRIMARY KEY, v INT)",
        )
        h.pg_exec_ok(pg_ref, f"INSERT INTO {ref_schema}.t VALUES (1, 10)")
        h.pg_exec_ok(
            pg_ref,
            f"CREATE TABLE {ref_schema}.bulk_cancel (id INT PRIMARY KEY, payload VARCHAR(128))",
        )
        h.pg_exec_ok(
            pg_ref,
            f"INSERT INTO {ref_schema}.bulk_cancel "
            f"SELECT g, 'cancel_' || lpad(g::text, 4, '0') || '_' || repeat('c', 64) "
            f"FROM generate_series(1, 60) g",
        )

        # Calibrate both autocommit and explicit_tx cancellation on upstream PG.
        for tx_mode in ("autocommit", "explicit_tx"):
            conn = h.open_pg_reference_extra()
            h.check(conn is not None, f"[pg_ref:{tx_mode}] failed to open ref conn")
            cancel_obj = None
            worker: threading.Thread | None = None
            try:
                h.pg_exec_ok(
                    conn,
                    "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
                )
                h.check(h.pg_tx_status(conn) == "I", f"[pg_ref:{tx_mode}] initial tx != I")
                if tx_mode == "explicit_tx":
                    h.pg_exec_ok(conn, "BEGIN")
                    h.check(h.pg_tx_status(conn) == "T", f"[pg_ref:{tx_mode}] tx != T after BEGIN")
                    upd = h.pg_exec_ok(
                        conn, f"UPDATE {ref_schema}.t SET v = 14 WHERE id = 1"
                    )
                    h.check(upd["command"] == "UPDATE 1", f"[pg_ref:{tx_mode}] UPDATE failed")
                    obs_before = h.pg_read_ordered_rows(ref_obs, f"{ref_schema}.t")
                    h.check(
                        obs_before["rows_text"] == [["1", "10"]],
                        f"[pg_ref:{tx_mode}] observer saw uncommitted write: {obs_before}",
                    )

                cancel_obj = h.pq.PQgetCancel(conn)
                h.check(bool(cancel_obj), f"[pg_ref:{tx_mode}] PQgetCancel returned NULL")
                ref_pid = h.pq.backend_pid(conn)

                wstate: dict[str, Any] = {
                    "rows_received": 0,
                    "copy_data_rc": None,
                    "all_results": [],
                    "final_obs": None,
                    "error": None,
                }
                # Stream 60 rows with per-row pg_sleep(0.25) (~15s total); synchronize via
                # pg_stat_activity so cancellation hits deterministically while COPY is active.
                copy_sql = (
                    f"COPY (SELECT b.id, b.payload FROM {ref_schema}.bulk_cancel b "
                    f"CROSS JOIN LATERAL (SELECT pg_sleep(0.25), b.id AS _keep) s) TO STDOUT"
                )

                def ref_copy_worker() -> None:
                    try:
                        res = h.pq.exec_simple(conn, copy_sql)
                        assert res, "PG ref PQexec returned NULL"
                        status = int(h.pq.PQresultStatus(res))
                        if status == PGRES_COPY_OUT:
                            h.pq.PQclear(res)
                            while True:
                                buf_ptr = c.c_void_p()
                                rc = int(pq_get_copy_data(conn, c.byref(buf_ptr), 0))
                                try:
                                    if rc > 0:
                                        wstate["rows_received"] += 1
                                    else:
                                        wstate["copy_data_rc"] = rc
                                        break
                                finally:
                                    if buf_ptr.value:
                                        pq_freemem(buf_ptr.value)
                            results: list[dict[str, Any]] = []
                            while True:
                                r = h.pq.PQgetResult(conn)
                                if not r:
                                    break
                                results.append(observe(h.pq, r))
                            wstate["all_results"] = results
                            if results:
                                wstate["final_obs"] = results[-1]
                        else:
                            obs = observe(h.pq, res)
                            wstate["all_results"] = [obs]
                            wstate["final_obs"] = obs
                    except Exception as exc:
                        wstate["error"] = redact_text(repr(exc))

                worker = threading.Thread(
                    target=ref_copy_worker,
                    name=f"pg_ref_cancel_{tx_mode}",
                    daemon=True,
                )
                worker.start()

                active_seen = False
                deadline = time.perf_counter() + 10.0
                while time.perf_counter() < deadline:
                    act = h.pg_exec_ok(
                        ref_obs,
                        f"SELECT state FROM pg_stat_activity "
                        f"WHERE pid = {ref_pid} AND state = 'active' AND query LIKE 'COPY %'",
                    )
                    if act["rows_text"]:
                        active_seen = True
                        break
                    time.sleep(0.02)
                h.check(
                    active_seen,
                    f"[pg_ref:{tx_mode}] timed out waiting for active COPY in pg_stat_activity",
                )

                errbuf = c.create_string_buffer(256)
                cancel_ok = bool(h.pq.PQcancel(cancel_obj, errbuf, len(errbuf)))
                h.check(
                    cancel_ok,
                    f"[pg_ref:{tx_mode}] PG ref PQcancel failed: "
                    f"{redact_text(errbuf.value.decode('utf-8', errors='replace'))}",
                )
                worker.join(timeout=15.0)
                h.check(
                    not worker.is_alive(),
                    f"[pg_ref:{tx_mode}] PG ref worker hung after PQcancel",
                )
                h.check(
                    wstate["error"] is None,
                    f"[pg_ref:{tx_mode}] PG ref worker error: {wstate['error']}",
                )
                final_obs = wstate["final_obs"]
                h.check(
                    final_obs is not None and final_obs["status"] == PGRES_FATAL_ERROR,
                    f"[pg_ref:{tx_mode}] PG ref expected FATAL_ERROR, got {wstate}",
                )
                h.check(
                    final_obs["errors"]["C"] == "57014",
                    f"[pg_ref:{tx_mode}] PG ref expected SQLSTATE 57014, got {final_obs}",
                )
                post_tx = h.pg_tx_status(conn)
                mode_rec: dict[str, Any] = {
                    "rows_received": wstate["rows_received"],
                    "cancel_sqlstate": final_obs["errors"]["C"],
                    "cancel_message": final_obs["errors"]["M"],
                    "post_cancel_tx_status": post_tx,
                }
                if tx_mode == "autocommit":
                    h.check(post_tx == "I", f"[pg_ref:autocommit] expected I, got {post_tx}")
                    after_simple = h.pg_read_ordered_rows(conn, f"{ref_schema}.t")
                    h.check(
                        after_simple["rows_text"] == [["1", "10"]],
                        f"[pg_ref:autocommit] post-cancel SELECT mismatch: {after_simple}",
                    )
                    mode_rec["post_simple_fields"] = after_simple["fields"]
                    mode_rec["post_simple_rows"] = after_simple["rows_text"]
                else:
                    h.check(post_tx == "E", f"[pg_ref:explicit_tx] expected E, got {post_tx}")
                    err_s = h.pg_exec_err(
                        conn, f"SELECT id, v FROM {ref_schema}.t ORDER BY id", "25P02"
                    )
                    h.check(
                        h.pg_tx_status(conn) == "E",
                        "[pg_ref:explicit_tx] tx_status drifted from E after simple 25P02",
                    )
                    err_e = h.pg_exec_params(
                        conn,
                        f"SELECT id, v FROM {ref_schema}.t WHERE id = $1 ORDER BY id",
                        param_types=[OID_INT4],
                        param_values=["1"],
                        param_formats=[0],
                        result_format=0,
                    )
                    h.check(
                        err_e["status"] == PGRES_FATAL_ERROR and err_e["errors"]["C"] == "25P02",
                        f"[pg_ref:explicit_tx] extended query expected 25P02, got {err_e}",
                    )
                    h.check(
                        h.pg_tx_status(conn) == "E",
                        "[pg_ref:explicit_tx] Sync must preserve E on PG ref",
                    )
                    obs_in_e = h.pg_read_ordered_rows(ref_obs, f"{ref_schema}.t")
                    h.check(
                        obs_in_e["rows_text"] == [["1", "10"]],
                        f"[pg_ref:explicit_tx] observer in E saw {obs_in_e}",
                    )
                    rb = h.pg_exec_ok(conn, "ROLLBACK")
                    h.check(
                        rb["command"] == "ROLLBACK" and h.pg_tx_status(conn) == "I",
                        f"[pg_ref:explicit_tx] ROLLBACK failed: {rb}",
                    )
                    after_simple = h.pg_read_ordered_rows(conn, f"{ref_schema}.t")
                    after_obs = h.pg_read_ordered_rows(ref_obs, f"{ref_schema}.t")
                    h.check(
                        after_simple["rows_text"] == [["1", "10"]]
                        and after_obs["rows_text"] == [["1", "10"]],
                        f"[pg_ref:explicit_tx] post-rollback read mismatch: {after_simple}, {after_obs}",
                    )
                    mode_rec["followup_simple_sqlstate"] = err_s["errors"]["C"]
                    mode_rec["followup_extended_sqlstate"] = err_e["errors"]["C"]
                    mode_rec["tx_status_after_rollback"] = h.pg_tx_status(conn)
                    mode_rec["post_simple_fields"] = after_simple["fields"]
                    mode_rec["post_simple_rows"] = after_simple["rows_text"]
                ref_results["modes"][tx_mode] = mode_rec
            finally:
                if worker is not None and worker.is_alive() and cancel_obj:
                    try:
                        eb = c.create_string_buffer(256)
                        h.pq.PQcancel(cancel_obj, eb, len(eb))
                    except Exception:
                        pass
                    worker.join(timeout=5.0)
                if cancel_obj:
                    h.pq.PQfreeCancel(cancel_obj)
                if worker is None or not worker.is_alive():
                    h.close_pg(conn)
    finally:
        try:
            h.pg_exec_ok(pg_ref, f"DROP SCHEMA IF EXISTS {ref_schema} CASCADE")
            chk = h.pg_exec_ok(
                pg_ref,
                f"SELECT schema_name FROM information_schema.schemata "
                f"WHERE schema_name = '{ref_schema}'",
            )
            h.check(
                chk["rows_text"] == [],
                f"[pg_ref] schema {ref_schema} still present after DROP: {chk}",
            )
            ref_results["cleanup_verified"] = True
        except Exception as exc:
            h.cleanup_errors.append(f"pg_ref_cleanup: {redact_text(str(exc))}")
        if ref_obs is not None:
            h.close_pg(ref_obs)

    return ref_results


def run_mysql_reference_calibration(
    h: CoexistHarness,
    my_ref: MysqlWireClient,
    local_t_null_cols: list[dict[str, Any]],
) -> dict[str, Any]:
    """Replay COM_QUERY & COM_STMT reads of D.t_null, D.t, E.t on MySQL 8 reference."""
    suffix = f"{os.getpid()}_{int(time.time() * 1000) % 1000000}"
    ref_d = f"pg20_ref24_d_{suffix}"
    ref_e = f"pg20_ref24_e_{suffix}"
    res_info: dict[str, Any] = {
        "ref_d": ref_d,
        "ref_e": ref_e,
        "version": h.reference_info.get("mysql", {}).get("version", ""),
        "metadata_deltas": [],
        "cleanup_verified": False,
    }
    try:
        h.mysql_ok(my_ref, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        h.mysql_ok(my_ref, "SET autocommit = 1")
        h.mysql_ok(my_ref, f"CREATE DATABASE `{ref_d}`")
        h.mysql_ok(my_ref, f"CREATE DATABASE `{ref_e}`")
        h.mysql_ok(
            my_ref, f"CREATE TABLE `{ref_d}`.`t` (id INT PRIMARY KEY, v INT)"
        )
        h.mysql_ok(my_ref, f"INSERT INTO `{ref_d}`.`t` VALUES (1, 10)")
        h.mysql_ok(
            my_ref,
            f"CREATE TABLE `{ref_d}`.`t_null` (id INT PRIMARY KEY, v INT, note VARCHAR(32))",
        )
        h.mysql_ok(my_ref, f"INSERT INTO `{ref_d}`.`t_null` VALUES (1, 10, NULL)")
        h.mysql_ok(
            my_ref, f"CREATE TABLE `{ref_e}`.`t` (id INT PRIMARY KEY, v INT)"
        )
        h.mysql_ok(my_ref, f"INSERT INTO `{ref_e}`.`t` VALUES (1, 90)")

        q_null = h.mysql_ok(
            my_ref, f"SELECT id, v, note FROM `{ref_d}`.`t_null` ORDER BY id"
        )
        h.check(
            q_null["rows"] == [["1", "10", None]],
            f"[mysql_ref] COM_QUERY t_null mismatch: {q_null}",
        )
        ref_cols = verify_mysql_t_null_columns(
            h, mysql_col_meta(q_null), "mysql_ref_t_null"
        )

        prep = my_ref.stmt_prepare(
            f"SELECT id, v, note FROM `{ref_d}`.`t_null` WHERE id = ?"
        )
        h.check(prep["ok"], f"[mysql_ref] COM_STMT_PREPARE failed: {prep}")
        stmt_id = prep["stmt_id"]
        try:
            exec_res = my_ref.stmt_execute(stmt_id, [(MYSQL_TYPE_LONG, 1)])
            h.check(
                exec_res["ok"] and exec_res["rows"] == [["1", "10", None]],
                f"[mysql_ref] COM_STMT_EXECUTE mismatch: {exec_res}",
            )
            verify_mysql_t_null_columns(
                h, mysql_col_meta(exec_res), "mysql_ref_t_null_prepared"
            )
        finally:
            my_ref.stmt_close(stmt_id)

        q_d = h.mysql_ok(my_ref, f"SELECT id, v FROM `{ref_d}`.`t` ORDER BY id")
        q_e = h.mysql_ok(my_ref, f"SELECT id, v FROM `{ref_e}`.`t` ORDER BY id")
        h.check(q_d["rows"] == [["1", "10"]], f"[mysql_ref] D.t mismatch: {q_d}")
        h.check(q_e["rows"] == [["1", "90"]], f"[mysql_ref] E.t mismatch: {q_e}")

        # Compare core semantic fields strictly; record non-semantic protocol deltas transparently.
        deltas: list[dict[str, Any]] = []
        for lc, rc in zip(local_t_null_cols, ref_cols):
            h.check(
                lc["name"] == rc["name"]
                and lc["type_code"] == rc["type_code"]
                and lc["decimals"] == rc["decimals"],
                f"[mysql_ref] core ColumnDefinition41 mismatch: local={lc}, ref={rc}",
            )
            for k in ("flags", "charset", "length"):
                if lc[k] != rc[k]:
                    deltas.append(
                        {"column": lc["name"], "field": k, "local": lc[k], "ref": rc[k]}
                    )
        res_info["t_null_columns_ref"] = ref_cols
        res_info["metadata_deltas"] = deltas
        res_info["d_t_rows"] = q_d["rows"]
        res_info["e_t_rows"] = q_e["rows"]
    finally:
        try:
            h.mysql_ok(my_ref, f"DROP DATABASE IF EXISTS `{ref_d}`")
            h.mysql_ok(my_ref, f"DROP DATABASE IF EXISTS `{ref_e}`")
            chk = h.mysql_ok(
                my_ref,
                f"SELECT SCHEMA_NAME FROM information_schema.schemata "
                f"WHERE SCHEMA_NAME IN ('{ref_d}', '{ref_e}')",
            )
            h.check(
                chk["rows"] == [],
                f"[mysql_ref] ref databases remained after DROP: {chk}",
            )
            res_info["cleanup_verified"] = True
        except Exception as exc:
            h.cleanup_errors.append(f"mysql_ref_cleanup: {redact_text(str(exc))}")

    return res_info


def compare_pg_fields_with_ref(
    h: CoexistHarness,
    local_fields: list[dict[str, Any]],
    ref_fields: list[dict[str, Any]],
    context: str,
) -> dict[str, Any]:
    h.check(
        len(local_fields) == len(ref_fields),
        f"[{context}] PG field count mismatch: local={local_fields}, ref={ref_fields}",
    )
    deltas: list[dict[str, Any]] = []
    for lf, rf in zip(local_fields, ref_fields):
        for k in ("name", "oid", "size", "mod", "format"):
            h.check(
                lf[k] == rf[k],
                f"[{context}] PG field {k} mismatch: local={lf}, ref={rf}",
            )
        for k in ("table", "attribute"):
            if lf[k] != rf[k]:
                deltas.append({"field": lf["name"], "key": k, "local": lf[k], "ref": rf[k]})
    return {"matched_core_fields": ["name", "oid", "size", "mod", "format"], "origin_deltas": deltas}


def run_cancel_scenario(
    h: CoexistHarness,
    m_probe: PersistentMysqlProbe,
    pq_get_copy_data: Any,
    pq_freemem: Any,
    stage: str,
    tx_mode: str,
    want_proto: str,
    completion_races: list[dict[str, Any]],
    pg_ref_cal: dict[str, Any] | None,
    my_ref_cal: dict[str, Any] | None,
) -> None:
    proto_label, extra_params = select_protocol_params(h, want_proto)
    scenario_key = f"{stage}_{tx_mode}"
    case_id = f"cancel_{scenario_key}"
    expected_rows_before_cancel = 5 if stage == "after_row" else 0

    # --- Phase 1: Before cancel ---
    m_before = m_probe.read_window_bundle(f"before_{scenario_key}")

    conn_a = h.open_pg(h.db_d, extra_params=extra_params)
    conn_a2: Any | None = None
    cancel_obj = None
    worker: threading.Thread | None = None
    barrier_armed = False
    barrier_released = False

    try:
        h.pg_exec_ok(conn_a, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        a_ctx = h.capture_pg_session_context(conn_a)
        h.check(
            a_ctx["transaction_isolation"] == "read committed",
            f"[{case_id}] PG isolation mismatch: {a_ctx}",
        )
        h.check(
            a_ctx["current_database"] == h.db_d and a_ctx["current_schema"] == "public",
            f"[{case_id}] PG database/schema mismatch: {a_ctx}",
        )
        h.check(
            a_ctx["tx_status"] == "I",
            f"[{case_id}] PG initial tx_status must be I: {a_ctx}",
        )
        init_pg_t = h.pg_read_ordered_rows(conn_a, "public.t")
        h.check(
            init_pg_t["rows_text"] == [["1", "10"]],
            f"[{case_id}] PG initial public.t mismatch: {init_pg_t}",
        )

        pre_copy_isolation: dict[str, Any] | None = None
        if tx_mode == "explicit_tx":
            h.pg_exec_ok(conn_a, "BEGIN")
            h.check(h.pg_tx_status(conn_a) == "T", f"[{case_id}] expected T after BEGIN")
            upd = h.pg_exec_ok(conn_a, "UPDATE public.t SET v = 14 WHERE id = 1")
            h.check(upd["command"] == "UPDATE 1", f"[{case_id}] UPDATE 14 failed: {upd}")
            own_read = h.pg_read_ordered_rows(conn_a, "public.t")
            h.check(
                own_read["rows_text"] == [["1", "14"]],
                f"[{case_id}] own tx read expected 14: {own_read}",
            )
            # Confirm uncommitted update is NOT visible to MySQL M before COPY starts.
            m_pre_d = m_probe.read_t_ordered(h.db_d, 10, f"pre_copy_isolation_{scenario_key}")
            m_pre_e = m_probe.read_t_ordered(h.db_e, 90, f"pre_copy_sentinel_{scenario_key}")
            pre_copy_isolation = {
                "pg_own_read": own_read["rows_text"],
                "mysql_d_t": m_pre_d["rows"],
                "mysql_e_t": m_pre_e["rows"],
            }

        h.record_stage(
            case_id,
            "before_cancel",
            "dual",
            {
                "stage": stage,
                "tx_mode": tx_mode,
                "protocol": proto_label,
                "pg_session": a_ctx,
                "pre_copy_isolation": pre_copy_isolation,
                "mysql_before": m_before,
            },
            capability=_CAPABILITY,
        )

        # Allocate PGcancel before launching worker thread; PQcancel() is thread-safe.
        # NEVER log or persist cancel_key or raw cancel object bytes.
        cancel_obj = h.pq.PQgetCancel(conn_a)
        h.check(bool(cancel_obj), f"[{case_id}] PQgetCancel returned NULL")
        target_backend_pid = h.pq.backend_pid(conn_a)

        # Arm deterministic server barrier for this stage & tx_mode.
        h.checkpoint(f"arm_cancel_{scenario_key}")
        barrier_armed = True

        worker_state: dict[str, Any] = {
            "init_status": None,
            "rows_received": 0,
            "copy_data_rc": None,
            "final_obs": None,
            "all_results": [],
            "error": None,
            "worker_done_ts_ms": None,
        }

        def copy_worker() -> None:
            try:
                res = h.pq.exec_simple(conn_a, "COPY public.bulk_cancel TO STDOUT")
                assert res, "PQexec returned NULL"
                status = int(h.pq.PQresultStatus(res))
                worker_state["init_status"] = status
                if status == PGRES_COPY_OUT:
                    h.pq.PQclear(res)
                    while True:
                        buf_ptr = c.c_void_p()
                        rc = int(pq_get_copy_data(conn_a, c.byref(buf_ptr), 0))
                        try:
                            if rc > 0:
                                worker_state["rows_received"] += 1
                            else:
                                worker_state["copy_data_rc"] = rc
                                break
                        finally:
                            if buf_ptr.value:
                                pq_freemem(buf_ptr.value)
                    results: list[dict[str, Any]] = []
                    while True:
                        r = h.pq.PQgetResult(conn_a)
                        if not r:
                            break
                        results.append(observe(h.pq, r))
                    worker_state["all_results"] = results
                    if results:
                        worker_state["final_obs"] = results[-1]
                else:
                    obs = observe(h.pq, res)
                    worker_state["all_results"] = [obs]
                    worker_state["final_obs"] = obs
            except Exception as exc:  # pragma: no cover - surfaced on join
                worker_state["error"] = redact_text(repr(exc))
            finally:
                worker_state["worker_done_ts_ms"] = now_ms()

        worker = threading.Thread(
            target=copy_worker, name=f"pg_copy_cancel_{scenario_key}", daemon=True
        )
        worker.start()

        # --- Phase 2: Wait for server barrier & prove M completes inside active window ---
        h.checkpoint(f"wait_cancel_{scenario_key}")
        barrier_entered_ts_ms = now_ms()

        # While PG is paused inside the target barrier, M reads D.t_null (plain + prepared),
        # D.t (= 10, never 14), and E.t (= 90).
        m_during = m_probe.read_window_bundle(f"during_{scenario_key}")

        # Verify on the server BEFORE issuing PQcancel that PG is STILL paused at the barrier.
        h.checkpoint(f"confirm_cancel_still_paused_{scenario_key}")
        still_paused_ts_ms = now_ms()

        h.check(
            m_during["window_start_ts_ms"] >= barrier_entered_ts_ms,
            f"[{case_id}] M during window started before barrier entry: "
            f"{m_during['window_start_ts_ms']} < {barrier_entered_ts_ms}",
        )
        h.check(
            m_during["window_end_ts_ms"] <= still_paused_ts_ms,
            f"[{case_id}] M during window ended after still-paused confirmation: "
            f"{m_during['window_end_ts_ms']} > {still_paused_ts_ms}",
        )
        h.record_stage(
            case_id,
            "during_barrier",
            "dual",
            {
                "barrier_entered_ts_ms": barrier_entered_ts_ms,
                "still_paused_ts_ms": still_paused_ts_ms,
                "m_strictly_inside_active_window": True,
                "mysql_during": m_during,
            },
            capability=_CAPABILITY,
        )

        # --- Phase 3: Fact 1 - Cancel dispatched over independent TCP connection ---
        errbuf = c.create_string_buffer(256)
        cancel_dispatch_start_ts = now_ms()
        t_cancel = time.perf_counter()
        cancel_ok = bool(h.pq.PQcancel(cancel_obj, errbuf, len(errbuf)))
        cancel_dispatch_elapsed_ms = round((time.perf_counter() - t_cancel) * 1000.0, 3)
        cancel_dispatch_end_ts = now_ms()
        cancel_err = redact_text(errbuf.value.decode("utf-8", errors="replace"))
        h.check(cancel_ok, f"[{case_id}] PQcancel failed: {cancel_err!r}")

        cancel_dispatched_fact = {
            "target_backend_pid": target_backend_pid,
            "cancel_dispatched": cancel_ok,
            "cancel_error": cancel_err,
            "dispatch_start_ts_ms": cancel_dispatch_start_ts,
            "dispatch_end_ts_ms": cancel_dispatch_end_ts,
            "dispatch_elapsed_ms": cancel_dispatch_elapsed_ms,
            "independent_cancel_connection": True,
        }
        h.record_stage(
            case_id,
            "cancel_dispatched",
            "pg",
            cancel_dispatched_fact,
            capability=_CAPABILITY,
        )

        # --- Phase 4: Fact 2 - Main request hits 57014 (woken by CancelRequest itself) ---
        # Do NOT release the barrier before worker finishes: server barrier/write_block
        # wakes directly on cancel.is_cancelled(), proving CancelRequest itself interrupted
        # the active command rather than a synthetic release racing to completion.
        worker.join(timeout=20.0)
        h.check(not worker.is_alive(), f"[{case_id}] COPY worker thread hung after cancel")

        # Cleanly drop Rust barrier/write_block guard now that worker has terminated.
        h.checkpoint(f"release_cancel_{scenario_key}")
        barrier_released = True

        h.check(
            worker_state["error"] is None,
            f"[{case_id}] COPY worker raised exception: {worker_state}",
        )
        final_obs = worker_state["final_obs"]
        h.check(final_obs is not None, f"[{case_id}] COPY worker produced no final result")
        h.check(
            worker_state["init_status"] == PGRES_COPY_OUT,
            f"[{case_id}] expected PGRES_COPY_OUT initial status, got {worker_state['init_status']}",
        )
        h.check(
            worker_state["copy_data_rc"] == -1,
            f"[{case_id}] expected PQgetCopyData termination rc == -1, got {worker_state['copy_data_rc']}",
        )

        # Completion race must be recorded separately and NEVER masquerade as cancel hit.
        if final_obs["status"] == PGRES_COMMAND_OK:
            race_record = {
                "scenario": scenario_key,
                "protocol": proto_label,
                "rows_received": worker_state["rows_received"],
                "final_obs": final_obs,
                "tx_status": h.pg_tx_status(conn_a),
            }
            completion_races.append(race_record)
            h.record_stage(
                case_id,
                "completion_race",
                "pg",
                race_record,
                capability=_CAPABILITY,
            )
            if tx_mode == "explicit_tx" and h.pg_tx_status(conn_a) in ("T", "E"):
                h.pg_exec_ok(conn_a, "ROLLBACK")
            raise AssertionError(
                f"{case_id}: completion race occurred despite server barrier: {race_record!r}"
            )

        h.check(
            final_obs["status"] == PGRES_FATAL_ERROR,
            f"[{case_id}] expected PGRES_FATAL_ERROR after cancel, got {worker_state}",
        )
        h.check(
            final_obs["errors"]["C"] == "57014",
            f"[{case_id}] expected SQLSTATE 57014, got {final_obs}",
        )
        h.check(
            all(
                r["status"] not in (PGRES_COMMAND_OK, PGRES_TUPLES_OK)
                for r in worker_state["all_results"]
            ),
            f"[{case_id}] fake success result frame emitted alongside cancel error: {worker_state['all_results']}",
        )
        h.check(
            worker_state["rows_received"] == expected_rows_before_cancel,
            f"[{case_id}] rows_received_before_cancel expected {expected_rows_before_cancel}, "
            f"got {worker_state['rows_received']}",
        )

        post_tx_status = h.pg_tx_status(conn_a)
        recovery_details: dict[str, Any] = {}

        # Open independent PG connection A2 to verify cross-connection isolation & service.
        conn_a2 = h.open_pg(h.db_d, extra_params=extra_params)
        h.pg_exec_ok(conn_a2, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")

        if tx_mode == "autocommit":
            h.check(
                post_tx_status == "I",
                f"[{case_id}] autocommit cancel must end in I, got {post_tx_status!r}",
            )
            a_rec = pg_verify_recovery_queries(
                h, conn_a, f"{scenario_key}_a", f"{case_id}:conn_a"
            )
            a2_rec = pg_verify_recovery_queries(
                h, conn_a2, f"{scenario_key}_a2", f"{case_id}:conn_a2"
            )
            recovery_details = {
                "conn_a_recovery": a_rec,
                "conn_a2_recovery": a2_rec,
            }
        else:
            h.check(
                post_tx_status == "E",
                f"[{case_id}] explicit_tx cancel must enter E, got {post_tx_status!r}",
            )
            # Follow-up Simple query must fail with 25P02 and stay in E.
            err_simple = h.pg_exec_err(
                conn_a, "SELECT id, v FROM public.t ORDER BY id", expected_sqlstate="25P02"
            )
            h.check(
                h.pg_tx_status(conn_a) == "E",
                f"[{case_id}] simple 25P02 must preserve E, got {h.pg_tx_status(conn_a)!r}",
            )
            # Follow-up Extended query (Parse+Bind+Describe+Execute+Sync) must fail with
            # 25P02 and Sync must preserve E.
            err_ext = h.pg_exec_params(
                conn_a,
                "SELECT id, v FROM public.t WHERE id = $1 ORDER BY id",
                param_types=[OID_INT4],
                param_values=["1"],
                param_formats=[0],
                result_format=0,
            )
            h.check(
                err_ext["status"] == PGRES_FATAL_ERROR and err_ext["errors"]["C"] == "25P02",
                f"[{case_id}] extended query in E expected 25P02, got {err_ext}",
            )
            h.check(
                h.pg_tx_status(conn_a) == "E",
                f"[{case_id}] Sync must NOT clear E, got {h.pg_tx_status(conn_a)!r}",
            )
            # Follow-up Prepared (Parse+Sync) must also fail with 25P02 and keep E.
            err_prep = h.pg_prepare(
                conn_a,
                f"st_in_e_{scenario_key}",
                "SELECT id, v FROM public.t WHERE id = $1 ORDER BY id",
                param_types=[OID_INT4],
            )
            h.check(
                err_prep["status"] == PGRES_FATAL_ERROR and err_prep["errors"]["C"] == "25P02",
                f"[{case_id}] PQprepare in E expected 25P02, got {err_prep}",
            )
            h.check(
                h.pg_tx_status(conn_a) == "E",
                f"[{case_id}] PQprepare Sync must preserve E, got {h.pg_tx_status(conn_a)!r}",
            )

            # Confirm neither MySQL M nor independent PG A2 sees uncommitted v = 14 in E.
            m_in_e_d = m_probe.read_t_ordered(h.db_d, 10, f"in_error_d_{scenario_key}")
            m_in_e_e = m_probe.read_t_ordered(h.db_e, 90, f"in_error_e_{scenario_key}")
            a2_in_e = h.pg_read_ordered_rows(conn_a2, "public.t")
            h.check(
                a2_in_e["rows_text"] == [["1", "10"]],
                f"[{case_id}] A2 saw leaked uncommitted write while A in E: {a2_in_e}",
            )

            # ROLLBACK restores I and rolls back uncommitted v = 14.
            rb = h.pg_exec_ok(conn_a, "ROLLBACK")
            h.check(rb["command"] == "ROLLBACK", f"[{case_id}] ROLLBACK cmd mismatch: {rb}")
            tx_after_rb = h.pg_tx_status(conn_a)
            h.check(
                tx_after_rb == "I",
                f"[{case_id}] main connection remained in {tx_after_rb!r} after ROLLBACK (expected I)",
            )

            a_rec = pg_verify_recovery_queries(
                h, conn_a, f"{scenario_key}_a", f"{case_id}:conn_a_post_rb"
            )
            a2_rec = pg_verify_recovery_queries(
                h, conn_a2, f"{scenario_key}_a2", f"{case_id}:conn_a2_post_rb"
            )
            recovery_details = {
                "followup_simple_sqlstate": err_simple["errors"]["C"],
                "followup_simple_message": err_simple["errors"]["M"],
                "followup_extended_sync_sqlstate": err_ext["errors"]["C"],
                "followup_prepared_sync_sqlstate": err_prep["errors"]["C"],
                "mysql_in_error_d_t": m_in_e_d,
                "mysql_in_error_e_t": m_in_e_e,
                "conn_a2_in_error_rows": a2_in_e["rows_text"],
                "rollback_cmd": rb["command"],
                "tx_status_after_rollback": tx_after_rb,
                "conn_a_recovery": a_rec,
                "conn_a2_recovery": a2_rec,
            }

        cancel_hit_fact = {
            "init_status": worker_state["init_status"],
            "copy_data_rc": worker_state["copy_data_rc"],
            "rows_received_before_cancel": worker_state["rows_received"],
            "drained_result_count": len(worker_state["all_results"]),
            "cancel_sqlstate": final_obs["errors"]["C"],
            "cancel_severity": final_obs["errors"].get("V") or final_obs["errors"].get("S", ""),
            "cancel_message": final_obs["errors"]["M"],
            "post_cancel_tx_status": post_tx_status,
            "worker_done_ts_ms": worker_state["worker_done_ts_ms"],
            "recovery": recovery_details,
        }
        h.record_stage(
            case_id,
            "cancel_hit",
            "pg",
            cancel_hit_fact,
            capability=_CAPABILITY,
        )

        # --- Phase 5: Fact 3 - Free cancel obj, close PG connections, verify reclaim & M after ---
        if cancel_obj:
            h.pq.PQfreeCancel(cancel_obj)
            cancel_obj = None
        if conn_a2 is not None:
            h.close_pg(conn_a2)
            conn_a2 = None
        h.close_pg(conn_a)
        conn_a = None

        # Rust verifies all PG workers/sockets/contexts/queries/copy_out/guards return to 0
        # within the frozen reclaim deadline.
        h.checkpoint(f"verify_cancel_reclaimed_{scenario_key}")
        reclaimed_ts_ms = now_ms()

        m_after = m_probe.read_window_bundle(f"after_{scenario_key}")
        h.record_stage(
            case_id,
            "reclaimed",
            "dual",
            {
                "cancel_object_freed": True,
                "worker_thread_joined": True,
                "pg_connections_closed": True,
                "reclaimed_ts_ms": reclaimed_ts_ms,
                "mysql_after": m_after,
            },
            capability=_CAPABILITY,
        )

        # Compare against PG & MySQL references when available.
        ref_diff: dict[str, Any] = {}
        pg_replayed = False
        pg_exact = False
        my_replayed = False
        if pg_ref_cal is not None and tx_mode in pg_ref_cal.get("modes", {}):
            ref_mode = pg_ref_cal["modes"][tx_mode]
            h.check(
                final_obs["errors"]["C"] == ref_mode["cancel_sqlstate"] == "57014",
                f"[{case_id}] PG ref cancel SQLSTATE mismatch: local={final_obs}, ref={ref_mode}",
            )
            h.check(
                post_tx_status == ref_mode["post_cancel_tx_status"],
                f"[{case_id}] PG ref post_tx_status mismatch: local={post_tx_status}, ref={ref_mode}",
            )
            if tx_mode == "explicit_tx":
                h.check(
                    recovery_details["followup_simple_sqlstate"]
                    == ref_mode["followup_simple_sqlstate"]
                    == "25P02",
                    f"[{case_id}] PG ref 25P02 simple mismatch",
                )
                h.check(
                    recovery_details["followup_extended_sync_sqlstate"]
                    == ref_mode["followup_extended_sqlstate"]
                    == "25P02",
                    f"[{case_id}] PG ref 25P02 extended mismatch",
                )
                h.check(
                    recovery_details["tx_status_after_rollback"]
                    == ref_mode["tx_status_after_rollback"]
                    == "I",
                    f"[{case_id}] PG ref rollback status mismatch",
                )
            field_cmp = compare_pg_fields_with_ref(
                h,
                recovery_details["conn_a_recovery"]["simple"]["fields"],
                ref_mode["post_simple_fields"],
                f"{case_id}:pg_ref_fields",
            )
            pg_exact = h.mark_pg_reference_replayed(case_id)
            pg_replayed = True
            ref_diff["pg"] = {
                "server_version_num": pg_ref_cal["server_version_num"],
                "exact_target_180006": pg_exact,
                "matched_tx_mode": tx_mode,
                "field_comparison": field_cmp,
            }
        if my_ref_cal is not None:
            my_replayed = h.mark_mysql_reference_replayed(case_id)
            ref_diff["mysql"] = {
                "version": my_ref_cal["version"],
                "t_null_and_t_values_matched": True,
                "metadata_deltas": my_ref_cal["metadata_deltas"],
            }

        h.record_case(
            case_id,
            {
                "stage": stage,
                "tx_mode": tx_mode,
                "protocol": proto_label,
                "negotiated_protocol": a_ctx["protocol_version"],
                "barrier_entered_ts_ms": barrier_entered_ts_ms,
                "still_paused_ts_ms": still_paused_ts_ms,
                "m_strictly_inside_active_window": True,
                "cancel_dispatched": cancel_dispatched_fact,
                "cancel_hit": cancel_hit_fact,
                "reclaimed": {
                    "reclaimed_ts_ms": reclaimed_ts_ms,
                    "cancel_object_freed": True,
                    "worker_thread_joined": True,
                },
                "mysql_before": m_before,
                "mysql_during": m_during,
                "mysql_after": m_after,
                "reference_diff": ref_diff,
            },
            category="business",
            capability=_CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=pg_replayed and my_replayed,
            exact_reference_replayed=pg_exact and my_replayed,
            cleanup_verified=False,
        )
    finally:
        if worker is not None and worker.is_alive():
            if cancel_obj:
                try:
                    cleanup_errbuf = c.create_string_buffer(256)
                    h.pq.PQcancel(cancel_obj, cleanup_errbuf, len(cleanup_errbuf))
                except Exception:
                    pass
            if barrier_armed and not barrier_released:
                try:
                    h.checkpoint(f"release_cancel_{scenario_key}")
                    barrier_released = True
                except Exception:
                    pass
            worker.join(timeout=5.0)
        elif barrier_armed and not barrier_released:
            try:
                h.checkpoint(f"release_cancel_{scenario_key}")
                barrier_released = True
            except Exception:
                pass
        if cancel_obj:
            h.pq.PQfreeCancel(cancel_obj)
        if conn_a2 is not None:
            h.close_pg(conn_a2)
        if conn_a is not None and (worker is None or not worker.is_alive()):
            h.close_pg(conn_a)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    policy_version = os.environ.get("PG20_CANCEL_POLICY_VERSION", "pg18-lifecycle-task36-v1")
    reclaim_deadline_ms = int(os.environ.get("PG20_CANCEL_RECLAIM_DEADLINE_MS", "5000"))

    with CoexistHarness(
        "24-cancel", pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        # Explicitly document scope boundary: COPY OUT cancellation is NOT extrapolated to ordinary SELECT.
        h.unverified.append(
            "ordinary_select_active_cancel_barrier "
            "(tracked by upstream task 18; COPY OUT cancel path not extrapolated to ordinary SELECT)"
        )

        pg_ref = h.open_pg_reference()
        my_ref = h.open_mysql_reference()
        pq_get_copy_data, pq_freemem = bind_copy_out_libpq(h.pq)

        # Persistent MySQL connection M held across all 6 cancel scenarios without reconnect.
        m_conn = h.open_mysql(db_d)
        pg_init = h.open_pg(db_d)
        try:
            h.configure_rc_isolation(pg_init, m_conn)
        finally:
            h.close_pg(pg_init)

        m_ctx = h.capture_mysql_session_context(m_conn)
        h.check(
            m_ctx["transaction_isolation"] == "READ-COMMITTED" and m_ctx["autocommit"] == "1",
            f"[setup] MySQL M session isolation/autocommit mismatch: {m_ctx}",
        )
        m_probe = PersistentMysqlProbe(h, m_conn, reclaim_deadline_ms)

        bidir_info = verify_bidirectional_identity(h, m_probe, m_conn)
        m_base = m_probe.read_window_bundle("baseline")

        # Run real reference calibrations (isolated dedicated schema/DB, verified dropped).
        pg_ref_cal: dict[str, Any] | None = None
        if pg_ref is not None:
            pg_ref_cal = run_pg_reference_cancel_calibration(
                h, pg_ref, pq_get_copy_data, pq_freemem
            )
            h.record_stage(
                "cancel_baseline",
                "pg_reference_calibration",
                "pg",
                pg_ref_cal,
                capability=_CAPABILITY,
            )

        my_ref_cal: dict[str, Any] | None = None
        if my_ref is not None:
            my_ref_cal = run_mysql_reference_calibration(
                h, my_ref, m_base["d_t_null"]["columns"]
            )
            h.record_stage(
                "cancel_baseline",
                "mysql_reference_calibration",
                "mysql",
                my_ref_cal,
                capability=_CAPABILITY,
            )

        h.record_case(
            "cancel_baseline",
            {
                "policy_version": policy_version,
                "reclaim_deadline_ms": reclaim_deadline_ms,
                "mysql_session": m_ctx,
                "bidirectional_identity": bidir_info,
                "mysql_baseline": m_base,
                "pg_reference_calibrated": pg_ref_cal is not None,
                "mysql_reference_calibrated": my_ref_cal is not None,
            },
            category="setup",
            capability=_CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=(pg_ref_cal is not None and my_ref_cal is not None),
            exact_reference_replayed=(
                pg_ref_cal is not None
                and pg_ref_cal.get("server_version_num") == "180006"
                and my_ref_cal is not None
            ),
            cleanup_verified=False,
        )

        # Exercise all 3 deterministic active barriers x 2 tx modes, alternating libpq 3.0 / 3.2.
        matrix = [
            ("materialize", "autocommit", "3.0"),
            ("materialize", "explicit_tx", "3.2"),
            ("after_row", "autocommit", "3.2"),
            ("after_row", "explicit_tx", "3.0"),
            ("blocked_send", "autocommit", "3.0"),
            ("blocked_send", "explicit_tx", "3.2"),
        ]
        completion_races: list[dict[str, Any]] = []
        for stage, tx_mode, want_proto in matrix:
            run_cancel_scenario(
                h,
                m_probe,
                pq_get_copy_data,
                pq_freemem,
                stage,
                tx_mode,
                want_proto,
                completion_races,
                pg_ref_cal,
                my_ref_cal,
            )

        # Final independent health verification across default / 3.0 / 3.2 PG + persistent M.
        final_pg_modes: dict[str, Any] = {}
        for proto_label, extra_params in h.protocol_modes():
            pg_final = h.open_pg(h.db_d, extra_params=extra_params)
            try:
                h.pg_exec_ok(pg_final, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                final_pg_modes[proto_label] = pg_verify_recovery_queries(
                    h,
                    pg_final,
                    f"final_{proto_label.replace('.', '_')}",
                    f"final:{proto_label}",
                )
            finally:
                h.close_pg(pg_final)

        m_final = m_probe.read_window_bundle("final")
        ping_res = m_conn.ping()
        h.check(ping_res["ok"], f"[final] persistent MySQL M COM_PING failed: {ping_res}")
        h.check(
            m_probe.error_count == 0,
            f"[final] persistent MySQL M accumulated errors: {m_probe.error_count}",
        )
        h.check(
            len(completion_races) == 0,
            f"[final] unexpected completion races recorded: {completion_races}",
        )

        # All business & setup cases verified clean (both local state and ref objects dropped).
        h.mark_cleanup_verified()
        h.record_case(
            "cancel_final_health",
            {
                "completion_races": completion_races,
                "persistent_mysql_connection_id": m_probe.initial_connection_id,
                "persistent_mysql_total_queries": m_probe.query_count,
                "persistent_mysql_error_count": m_probe.error_count,
                "persistent_mysql_ping": ping_res,
                "pg_final_modes": final_pg_modes,
                "mysql_final": m_final,
            },
            category="health",
            capability=_CAPABILITY,
            dialect="dual",
            local_passed=True,
            reference_replayed=(pg_ref_cal is not None and my_ref_cal is not None),
            exact_reference_replayed=(
                pg_ref_cal is not None
                and pg_ref_cal.get("server_version_num") == "180006"
                and my_ref_cal is not None
            ),
            cleanup_verified=True,
        )


if __name__ == "__main__":
    main()
