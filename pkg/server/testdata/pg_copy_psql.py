# Copyright 2026 AsterSQL.
"""Task 29: Real external psql script & client-side \\copy integration harness.

Exercises real PostgreSQL 18 `psql` against both AsterSQL and a fixed
PostgreSQL 18 reference instance (PG18_REFERENCE_DSN) over protocol 3.0 and 3.2:
- `COPY ... FROM STDIN` inline scripts (`-f`) and piped binary stdin (`-c`)
- `COPY ... TO STDOUT` across text, CSV, and binary (raw byte-for-byte + decoded)
- Client-side `\\copy` to/from local temporary files across text, CSV, and binary
  (including legacy `CSV HEADER` / `BINARY`, column-subset DEFAULT, full table,
  reordered columns, zero-row streams, and bidirectional file roundtrips)
- Dedicated PG18 `\\.` rule verification:
  * inline text script `\\.` terminator (does not leak into subsequent SQL)
  * client text file `\\.` end-of-data marker
  * PG18 CSV client file unquoted `\\.` treated as literal data + PG18
    single-column CSV `COPY OUT` quoting `\\.` as `"\\."`
  * PG18 CSV inline script quoted `"\\."` literal data + unquoted `\\.` terminator
- Extended query protocol in `psql` (`\\bind` + `\\g`) for COPY IN and COPY OUT
- Explicit transactions (`BEGIN`/`COMMIT`/`ROLLBACK`), `ON_ERROR_STOP=1` failure
  atomicity, in-session `ROLLBACK` recovery, and failed temp artifact deletion
- Server-side file / `PROGRAM` rejection (never grants server file access)
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg_copy_libpq import (  # noqa: E402
    CONNECTION_OK,
    PGCOPY_HEADER,
    PGCOPY_TRAILER,
    PGRES_COMMAND_OK,
    PGRES_TUPLES_OK,
    PQTRANS_IDLE,
    PQTRANS_INERROR,
    PQTRANS_INTRANS,
    PROTOCOLS,
    S0_IN_ROWS,
    S0_OUT_ROWS,
    LibpqCopyClient,
    _sanitize_value,
    build_pgcopy_binary,
    parse_pgcopy_binary,
    parse_pgcopy_csv_rows,
    parse_pgcopy_text_rows,
)

PSQL_VERSION_RE = re.compile(r"psql \(PostgreSQL\) (\d+)\.(\d+)")
SUBPROCESS_TIMEOUT_SECS = 30


def resolve_psql_binary() -> Path:
    """Locate a real PostgreSQL 18 `psql` executable (never silently skips)."""
    for env_key in ("PG_PSQL_BINARY", "PG_COPY_PSQL", "PSQL"):
        explicit = os.environ.get(env_key)
        if explicit:
            p = Path(explicit)
            assert p.exists() and os.access(p, os.X_OK), (
                f"{env_key}={explicit!r} does not point to an executable psql binary"
            )
            return p.resolve()

    candidates: list[str] = []
    if sys.platform == "darwin":
        candidates.extend(
            [
                "/opt/homebrew/opt/postgresql@18/bin/psql",
                "/opt/homebrew/opt/libpq/bin/psql",
                "/usr/local/opt/postgresql@18/bin/psql",
                "/usr/local/opt/libpq/bin/psql",
            ]
        )
    else:
        candidates.extend(
            [
                "/usr/lib/postgresql/18/bin/psql",
                "/usr/pgsql-18/bin/psql",
            ]
        )
    which_psql = shutil.which("psql")
    if which_psql:
        candidates.append(which_psql)

    for cand in candidates:
        p = Path(cand)
        if p.exists() and os.access(p, os.X_OK):
            return p.resolve()

    raise AssertionError(
        "real psql 18 binary is required (no skip); set PG_PSQL_BINARY or install PostgreSQL 18 psql"
    )


def parse_psql_version(version_output: str) -> dict[str, Any]:
    """Parse `psql --version` and require PostgreSQL 18.x (separating 18.4 vs 18.6)."""
    stripped = version_output.strip()
    m = PSQL_VERSION_RE.search(stripped)
    assert m, f"unexpected psql --version output: {stripped!r}"
    major = int(m.group(1))
    minor = int(m.group(2))
    assert major == 18, f"psql 18.x required for protocol 3.2 & PG18 COPY rules; got {stripped!r}"
    return {
        "psql_version": stripped,
        "psql_major": major,
        "psql_minor": minor,
        "psql_is_18_4": minor == 4,
        "psql_is_18_6": minor == 6,
    }


def build_psql_env(
    side: str,
    proto_label: str,
    pg_port: int | None = None,
    database: str | None = None,
    base_env: dict[str, str] | None = None,
) -> dict[str, str]:
    """Build a sanitized environment for `psql` with inherited `PG*` stripped."""
    src = os.environ if base_env is None else base_env
    env = {k: v for k, v in src.items() if not k.startswith("PG")}
    env["LC_ALL"] = "C"
    env["PGCLIENTENCODING"] = "UTF8"
    env["PGMINPROTOCOLVERSION"] = proto_label
    env["PGMAXPROTOCOLVERSION"] = proto_label
    env["PGCONNECT_TIMEOUT"] = "10"
    if side == "native":
        assert pg_port is not None and database is not None
        env["PGHOST"] = "127.0.0.1"
        env["PGPORT"] = str(pg_port)
        env["PGUSER"] = "root"
        env["PGDATABASE"] = database
        env["PGSSLMODE"] = "disable"
        env["PGGSSENCMODE"] = "disable"
    elif side == "reference":
        # Connection details are passed via `-d <reference_dsn>` so URI and
        # keyword=value DSNs both expand cleanly without leaking into PGDATABASE.
        pass
    else:
        raise ValueError(f"unknown side: {side!r}")
    return env


def format_psql_copy_path(path: Path) -> str:
    """Single-quote a client file path safely for `psql` `\\copy`."""
    raw = str(path)
    assert "\n" not in raw and "\r" not in raw and "\x00" not in raw, (
        f"unsafe control char in path: {raw!r}"
    )
    return "'" + raw.replace("'", "''") + "'"


def sorted_single_col_rows(rows: list[list[str | None]]) -> list[list[str | None]]:
    return sorted(rows, key=lambda r: (r[0] is None, "" if r[0] is None else r[0]))


class PsqlCopyHarness:
    """Manages real `psql` invocations, libpq observers, temp files, cleanup, and evidence."""

    def __init__(
        self,
        pg_port: int,
        database: str,
        evidence_dir: Path,
        in_table: str,
        out_table: str,
        mirror_table: str,
        dot_table: str,
    ) -> None:
        self.pg_port = int(pg_port)
        self.database = database
        self.evidence_dir = evidence_dir
        self.in_table = in_table
        self.out_table = out_table
        self.mirror_table = mirror_table
        self.dot_table = dot_table
        self.reference_dsn = os.environ.get("PG18_REFERENCE_DSN", "")
        assert self.reference_dsn, "PG18_REFERENCE_DSN is required (no skip)"

        self.psql_bin = resolve_psql_binary()
        self.psql_sha256 = hashlib.sha256(self.psql_bin.read_bytes()).hexdigest()
        ver_proc = subprocess.run(
            [str(self.psql_bin), "--version"],
            env={**{k: v for k, v in os.environ.items() if not k.startswith("PG")}, "LC_ALL": "C"},
            capture_output=True,
            timeout=10,
        )
        assert ver_proc.returncode == 0, (
            f"psql --version failed: {ver_proc.stderr.decode('utf-8', errors='replace')}"
        )
        self.psql_ver_info = parse_psql_version(ver_proc.stdout.decode("utf-8", errors="replace"))

        self.pq = LibpqCopyClient()
        self.temp_dir = Path(tempfile.mkdtemp(prefix=f"pg_copy_29_{os.getpid()}_")).resolve()
        self._connections: list[tuple[str, Any]] = []
        self._closed: set[int] = set()
        self._redactions = (self.reference_dsn,)
        self._scenarios: list[dict[str, Any]] = []
        self._checkpoints: list[str] = []
        self._versions: dict[str, Any] = {}
        self._file_seq = 0
        self._psql_invocations = 0

        def _on_signal(signum: int, _frame: Any) -> None:
            raise SystemExit(128 + signum)

        signal.signal(signal.SIGTERM, _on_signal)
        signal.signal(signal.SIGINT, _on_signal)

    def next_temp_path(self, name: str) -> Path:
        self._file_seq += 1
        return self.temp_dir / f"{self._file_seq:03d}_{name}"

    def write_temp_bytes(self, name: str, data: bytes) -> Path:
        path = self.next_temp_path(name)
        path.write_bytes(data)
        return path

    def write_temp_script(self, name: str, sql: str) -> Path:
        return self.write_temp_bytes(name, sql.encode("utf-8"))

    def run_psql(
        self,
        side: str,
        proto_label: str,
        *,
        script_path: Path | None = None,
        command: str | None = None,
        stdin_bytes: bytes | None = None,
        on_error_stop: bool = True,
        quiet: bool = False,
        extra_args: list[str] | None = None,
    ) -> dict[str, Any]:
        """Run real `psql` in binary capture mode (never silently skips or leaks DSN)."""
        assert (script_path is not None) ^ (command is not None), (
            "specify exactly one of script_path or command"
        )
        env = build_psql_env(side, proto_label, self.pg_port, self.database)
        argv = [str(self.psql_bin), "-X", "-w"]
        if quiet:
            argv.append("-q")
        if on_error_stop:
            argv.extend(["-v", "ON_ERROR_STOP=1"])
        if extra_args:
            argv.extend(extra_args)
        if side == "reference":
            argv.extend(["-d", self.reference_dsn])
        else:
            argv.extend(["-d", self.database])
        if script_path is not None:
            argv.extend(["-f", str(script_path)])
        else:
            assert command is not None
            argv.extend(["-c", command])

        self._psql_invocations += 1
        proc = subprocess.run(
            argv,
            input=stdin_bytes,
            env=env,
            capture_output=True,
            timeout=SUBPROCESS_TIMEOUT_SECS,
        )
        stderr_text = _sanitize_value(
            proc.stderr.decode("utf-8", errors="replace"), self._redactions
        )
        return {
            "side": side,
            "protocol": proto_label,
            "returncode": proc.returncode,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
            "stderr_text": stderr_text,
        }

    def open_observer(self, side: str, proto_label: str, expected_full_proto: int) -> Any:
        if side == "native":
            conn = self.pq.connect_params(
                [
                    "host",
                    "port",
                    "user",
                    "dbname",
                    "sslmode",
                    "gssencmode",
                    "connect_timeout",
                    "client_encoding",
                    "min_protocol_version",
                    "max_protocol_version",
                ],
                [
                    "127.0.0.1",
                    str(self.pg_port),
                    "root",
                    self.database,
                    "disable",
                    "disable",
                    "10",
                    "UTF8",
                    proto_label,
                    proto_label,
                ],
                expand_dbname=0,
            )
        elif side == "reference":
            conn = self.pq.connect_params(
                [
                    "dbname",
                    "client_encoding",
                    "min_protocol_version",
                    "max_protocol_version",
                ],
                [self.reference_dsn, "UTF8", proto_label, proto_label],
                expand_dbname=1,
            )
        else:
            raise ValueError(f"unknown side: {side!r}")

        assert conn, f"{side} observer allocation failed"
        if self.pq.status(conn) != CONNECTION_OK:
            msg = _sanitize_value(self.pq.error_message(conn), self._redactions)
            self.pq.finish(conn)
            raise AssertionError(f"{side} observer connect failed ({proto_label}): {msg}")
        self._connections.append((side, conn))

        actual_proto = self.pq.full_protocol_version(conn)
        assert actual_proto == expected_full_proto, (
            side,
            proto_label,
            actual_proto,
            expected_full_proto,
        )
        for set_sql in (
            "SET client_encoding = 'UTF8'",
            "SET TimeZone = 'UTC'",
            "SET DateStyle = 'ISO, MDY'",
        ):
            res = self.pq.exec_simple(conn, set_sql)
            assert res["status"] == PGRES_COMMAND_OK, (side, set_sql, res)
        return conn

    def close_conn(self, conn: Any) -> None:
        if conn and id(conn) not in self._closed:
            self._closed.add(id(conn))
            try:
                if self.pq.status(conn) == CONNECTION_OK:
                    tx = self.pq.transaction_status(conn)
                    if tx in (PQTRANS_INTRANS, PQTRANS_INERROR):
                        self.pq.exec_simple(conn, "ROLLBACK")
            finally:
                self.pq.finish(conn)

    def exec_ok(self, conn: Any, sql: str, expected_status: int | None = None) -> dict[str, Any]:
        out = self.pq.exec_simple(conn, sql)
        if expected_status is not None:
            assert out["status"] == expected_status, (sql, expected_status, out)
        else:
            assert out["status"] in (PGRES_COMMAND_OK, PGRES_TUPLES_OK), (sql, out)
        return out

    def query_in_table(self, conn: Any) -> dict[str, Any]:
        return self.exec_ok(
            conn,
            f"SELECT id, v, n FROM public.{self.in_table} ORDER BY id",
            PGRES_TUPLES_OK,
        )

    def query_out_table(self, conn: Any) -> dict[str, Any]:
        return self.exec_ok(
            conn,
            f"SELECT id, v FROM public.{self.out_table} ORDER BY id",
            PGRES_TUPLES_OK,
        )

    def query_mirror_table(self, conn: Any) -> dict[str, Any]:
        return self.exec_ok(
            conn,
            f"SELECT id, v FROM public.{self.mirror_table} ORDER BY id",
            PGRES_TUPLES_OK,
        )

    def query_dot_table(self, conn: Any) -> list[list[str | None]]:
        res = self.exec_ok(
            conn,
            f"SELECT v FROM public.{self.dot_table}",
            PGRES_TUPLES_OK,
        )
        return sorted_single_col_rows(res["rows_text"])

    def setup_fixtures(self, conn_nat: Any, conn_ref: Any) -> None:
        ddl_list = [
            f"DROP TABLE IF EXISTS public.{self.in_table}",
            f"DROP TABLE IF EXISTS public.{self.out_table}",
            f"DROP TABLE IF EXISTS public.{self.mirror_table}",
            f"DROP TABLE IF EXISTS public.{self.dot_table}",
            (
                f"CREATE TABLE public.{self.in_table} ("
                "id integer PRIMARY KEY, "
                "v text, "
                "n integer NOT NULL DEFAULT 7 CHECK (n > 0)"
                ")"
            ),
            f"INSERT INTO public.{self.in_table} VALUES (90, 'base', 7)",
            (
                f"CREATE TABLE public.{self.out_table} ("
                "id integer PRIMARY KEY, "
                "v text"
                ")"
            ),
            (
                f"CREATE TABLE public.{self.mirror_table} ("
                "id integer PRIMARY KEY, "
                "v text"
                ")"
            ),
            f"CREATE TABLE public.{self.dot_table} (v text)",
        ]
        insert_out_sql = f"INSERT INTO public.{self.out_table} VALUES ($1, $2)"
        for conn in (conn_nat, conn_ref):
            for sql in ddl_list:
                self.exec_ok(conn, sql, PGRES_COMMAND_OK)
            for row_id, row_v in S0_OUT_ROWS:
                ins = self.pq.exec_params_text(conn, insert_out_sql, [23, 25], [row_id, row_v])
                assert ins["status"] == PGRES_COMMAND_OK, (insert_out_sql, row_id, ins)
            assert self.pq.transaction_status(conn) == PQTRANS_IDLE

        # Verify S0 rows and column metadata (OID, size, typmod) match identically.
        in_nat = self.query_in_table(conn_nat)
        in_ref = self.query_in_table(conn_ref)
        assert in_nat["rows_text"] == S0_IN_ROWS and in_ref["rows_text"] == S0_IN_ROWS
        assert [(f["oid"], f["size"], f["mod"]) for f in in_nat["fields"]] == [
            (f["oid"], f["size"], f["mod"]) for f in in_ref["fields"]
        ], (in_nat["fields"], in_ref["fields"])

        out_nat = self.query_out_table(conn_nat)
        out_ref = self.query_out_table(conn_ref)
        assert out_nat["rows_text"] == S0_OUT_ROWS and out_ref["rows_text"] == S0_OUT_ROWS
        assert [(f["oid"], f["size"], f["mod"]) for f in out_nat["fields"]] == [
            (f["oid"], f["size"], f["mod"]) for f in out_ref["fields"]
        ], (out_nat["fields"], out_ref["fields"])

    def reset_in_table_s0(self, conn_nat: Any, conn_ref: Any) -> None:
        for conn in (conn_nat, conn_ref):
            self.exec_ok(
                conn, f"DELETE FROM public.{self.in_table} WHERE id <> 90", PGRES_COMMAND_OK
            )
            self.exec_ok(
                conn,
                f"UPDATE public.{self.in_table} SET v = 'base', n = 7 WHERE id = 90",
                PGRES_COMMAND_OK,
            )

    def clear_table(self, table: str, conn_nat: Any, conn_ref: Any) -> None:
        for conn in (conn_nat, conn_ref):
            self.exec_ok(conn, f"DELETE FROM public.{table}", PGRES_COMMAND_OK)

    def assert_in_table_equal(
        self,
        a_nat: Any,
        b_nat: Any,
        a_ref: Any,
        b_ref: Any,
        expected: list[list[str | None]],
        label: str,
    ) -> None:
        for tag, conn in (("A/native", a_nat), ("B/native", b_nat), ("A/ref", a_ref), ("B/ref", b_ref)):
            res = self.query_in_table(conn)
            assert res["rows_text"] == expected, (label, tag, res["rows_text"], expected)

    def assert_out_table_s0(self, b_nat: Any, b_ref: Any, label: str) -> None:
        nat = self.query_out_table(b_nat)
        ref = self.query_out_table(b_ref)
        assert nat["rows_text"] == S0_OUT_ROWS, (label, "native out_table changed", nat)
        assert ref["rows_text"] == S0_OUT_ROWS, (label, "ref out_table changed", ref)

    def assert_dot_table_equal(
        self,
        a_nat: Any,
        b_nat: Any,
        a_ref: Any,
        b_ref: Any,
        expected_sorted: list[list[str | None]],
        label: str,
    ) -> None:
        for tag, conn in (("A/native", a_nat), ("B/native", b_nat), ("A/ref", a_ref), ("B/ref", b_ref)):
            rows = self.query_dot_table(conn)
            assert rows == expected_sorted, (label, tag, rows, expected_sorted)

    def mysql_checkpoint(self, name: str) -> None:
        """Synchronize with Rust parent process so MySQL on the same Server verifies storage."""
        self._checkpoints.append(name)
        print(f"PG_COPY_CHECKPOINT {name}", flush=True)
        ack = sys.stdin.readline()
        assert ack.strip() == "continue", f"unexpected checkpoint ack for {name}: {ack!r}"

    def record_scenario(self, scenario_id: str, details: dict[str, Any]) -> None:
        entry = {"id": scenario_id, **details}
        self._scenarios.append(_sanitize_value(entry, self._redactions))

    def collect_versions(self, conn_nat: Any, conn_ref: Any) -> dict[str, Any]:
        nat_num = self.pq.server_version(conn_nat)
        nat_str = self.exec_ok(conn_nat, "SHOW server_version", PGRES_TUPLES_OK)["rows_text"][0][0]
        ref_num = self.pq.server_version(conn_ref)
        ref_str = self.exec_ok(conn_ref, "SHOW server_version", PGRES_TUPLES_OK)["rows_text"][0][0]

        assert 180000 <= ref_num < 190000, (
            f"PG18_REFERENCE_DSN must be PostgreSQL 18.x, got server_version_num={ref_num} ({ref_str})"
        )
        ref_major = ref_num // 10000
        ref_minor = ref_num % 100
        ref_is_18_4 = ref_num == 180004
        ref_is_18_6 = ref_num == 180006
        psql_is_18_6 = bool(self.psql_ver_info["psql_is_18_6"])
        unverified_items: list[str] = []
        if not psql_is_18_6:
            unverified_items.append(
                "exact PG 18.6 psql binary not present "
                f"(ran with {self.psql_ver_info['psql_version']})"
            )
        if not ref_is_18_6:
            unverified_items.append(
                "exact PG 18.6 reference server not present "
                f"(differential ran against PG {ref_major}.{ref_minor})"
            )
        versions = {
            **self.psql_ver_info,
            "psql_realpath": str(self.psql_bin),
            "psql_sha256": self.psql_sha256,
            "libpq_version": self.pq.lib_version,
            "native_server_version_num": nat_num,
            "native_server_version": nat_str,
            "reference_server_version_num": ref_num,
            "reference_server_version": ref_str,
            "reference_major": ref_major,
            "reference_minor": ref_minor,
            "reference_is_18_4": ref_is_18_4,
            "reference_is_18_6": ref_is_18_6,
            "exact_18_6_verified": psql_is_18_6 and ref_is_18_6,
            "unverified_items": unverified_items,
        }
        self._versions = versions
        return versions

    def cleanup_all(self) -> tuple[list[str], bool]:
        cleanup_errors: list[str] = []
        # 1. Rollback any live transaction on open observer connections.
        for side, conn in list(self._connections):
            if id(conn) in self._closed:
                continue
            try:
                if self.pq.status(conn) == CONNECTION_OK:
                    tx = self.pq.transaction_status(conn)
                    if tx in (PQTRANS_INTRANS, PQTRANS_INERROR):
                        self.pq.exec_simple(conn, "ROLLBACK")
            except Exception as exc:
                cleanup_errors.append(f"rollback({side}): {exc}")

        # 2. Drop ONLY our own fixture tables outside transactions on both sides.
        for side in ("native", "reference"):
            target = None
            for s_side, conn in self._connections:
                if s_side == side and id(conn) not in self._closed:
                    if self.pq.status(conn) == CONNECTION_OK:
                        target = conn
                        break
            opened_temp = None
            try:
                if target is None:
                    opened_temp = self.open_observer(side, "3.0", 30000)
                    target = opened_temp
                if target is not None:
                    if self.pq.transaction_status(target) in (PQTRANS_INTRANS, PQTRANS_INERROR):
                        self.pq.exec_simple(target, "ROLLBACK")
                    for tbl in (self.in_table, self.out_table, self.mirror_table, self.dot_table):
                        res = self.pq.exec_simple(target, f"DROP TABLE IF EXISTS public.{tbl}")
                        if res["status"] != PGRES_COMMAND_OK:
                            cleanup_errors.append(f"drop({side}, {tbl}): {res}")
            except Exception as exc:
                cleanup_errors.append(f"cleanup({side}): {exc}")
            finally:
                if opened_temp is not None:
                    self.close_conn(opened_temp)

        # 3. Close all remaining observer connections cleanly.
        for _side, conn in reversed(self._connections):
            if id(conn) not in self._closed:
                self._closed.add(id(conn))
                try:
                    self.pq.finish(conn)
                except Exception as exc:
                    cleanup_errors.append(f"finish: {exc}")

        # 4. Remove all temporary script/data/output files.
        temp_removed = False
        try:
            if self.temp_dir.exists():
                shutil.rmtree(self.temp_dir)
            temp_removed = not self.temp_dir.exists()
            if not temp_removed:
                cleanup_errors.append(f"temp_dir still exists: {self.temp_dir}")
        except Exception as exc:
            cleanup_errors.append(f"rmtree({self.temp_dir}): {exc}")

        return ([_sanitize_value(err, self._redactions) for err in cleanup_errors], temp_removed)

    def write_evidence(self, cleanup_errors: list[str], temp_dir_removed: bool) -> None:
        self.evidence_dir.mkdir(parents=True, exist_ok=True)
        unique_ids = sorted({s["id"] for s in self._scenarios})
        summary = _sanitize_value(
            {
                "task": "pg_copy_29",
                "versions": self._versions,
                "protocols": [p[0] for p in PROTOCOLS],
                "psql_invocations": self._psql_invocations,
                "passed": len(self._scenarios),
                "unique": len(unique_ids),
                "checkpoints": self._checkpoints,
                "temp_dir_removed": temp_dir_removed,
                "cleanup_errors": cleanup_errors,
            },
            self._redactions,
        )
        evidence = _sanitize_value(
            {
                "summary": summary,
                "scenarios": self._scenarios,
            },
            self._redactions,
        )
        summary_text = json.dumps(summary, ensure_ascii=False, indent=2)
        evidence_text = json.dumps(evidence, ensure_ascii=False, indent=2)
        assert self.reference_dsn not in summary_text, "DSN leaked into summary.json"
        assert self.reference_dsn not in evidence_text, "DSN leaked into evidence.json"
        (self.evidence_dir / "summary.json").write_text(summary_text, encoding="utf-8")
        (self.evidence_dir / "evidence.json").write_text(evidence_text, encoding="utf-8")


def assert_psql_ok(nat: dict[str, Any], ref: dict[str, Any], label: str) -> None:
    for side, out in (("native", nat), ("reference", ref)):
        assert out["returncode"] == 0, (
            f"{label} ({side}) exited {out['returncode']}: stderr={out['stderr_text']!r}"
        )


def assert_psql_failed(
    nat: dict[str, Any],
    ref: dict[str, Any],
    expected_rc: int,
    label: str,
) -> None:
    for side, out in (("native", nat), ("reference", ref)):
        assert out["returncode"] == expected_rc, (
            f"{label} ({side}) expected exit {expected_rc}, got {out['returncode']}; "
            f"stderr={out['stderr_text']!r}"
        )
        assert out["stderr_text"].strip(), f"{label} ({side}) expected non-empty stderr on failure"


def run_protocol_suite(
    h: PsqlCopyHarness, proto_label: str, expected_full_proto: int
) -> None:
    a_nat = h.open_observer("native", proto_label, expected_full_proto)
    b_nat = h.open_observer("native", proto_label, expected_full_proto)
    a_ref = h.open_observer("reference", proto_label, expected_full_proto)
    b_ref = h.open_observer("reference", proto_label, expected_full_proto)

    try:
        if not h._versions:
            h.collect_versions(a_nat, a_ref)

        h.setup_fixtures(a_nat, a_ref)
        h.mysql_checkpoint(f"baseline_{proto_label}")

        # ------------------------------------------------------------------
        # 1. psql inline text script (`-f`) with `\.` terminator + trailing
        #    SQL statements + column-subset DEFAULT + escaped `\\.` data.
        # ------------------------------------------------------------------
        text_script = h.write_temp_script(
            f"stdin_text_{proto_label}.sql",
            (
                f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT text);\n"
                "1\t\\N\t10\n"
                "2\t\t20\n"
                "3\té\t30\n"
                "4\t\\\\.\t40\n"
                "\\.\n"
                f"COPY public.{h.in_table} (id, v) FROM STDIN WITH (FORMAT text);\n"
                "5\tdefault_val\n"
                "\\.\n"
                f"INSERT INTO public.{h.in_table} VALUES (6, 'after_dot_marker', 60);\n"
                f"SELECT count(*) AS cnt FROM public.{h.in_table};\n"
            ),
        )
        t_nat = h.run_psql("native", proto_label, script_path=text_script)
        t_ref = h.run_psql("reference", proto_label, script_path=text_script)
        assert_psql_ok(t_nat, t_ref, f"{proto_label}/stdin_text_script")
        t_nat_out = t_nat["stdout"].decode("utf-8")
        t_ref_out = t_ref["stdout"].decode("utf-8")
        for tag in ("COPY 4", "COPY 1", "INSERT 0 1"):
            assert tag in t_nat_out and tag in t_ref_out, (tag, t_nat_out, t_ref_out)
        assert t_nat_out == t_ref_out, (t_nat_out, t_ref_out)

        expected_text_script = [
            ["1", None, "10"],
            ["2", "", "20"],
            ["3", "é", "30"],
            ["4", "\\.", "40"],
            ["5", "default_val", "7"],
            ["6", "after_dot_marker", "60"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_text_script, f"{proto_label}/stdin_text_script"
        )
        h.assert_out_table_s0(b_nat, b_ref, f"{proto_label}/stdin_text_script")
        h.mysql_checkpoint(f"after_psql_text_script_{proto_label}")
        h.record_scenario(
            f"{proto_label}/psql_stdin_text_script_and_dot_terminator",
            {
                "protocol": proto_label,
                "stdout_matches_reference": True,
                "rows_verified": len(expected_text_script),
                "trailing_sql_executed": True,
            },
        )
        h.reset_in_table_s0(a_nat, a_ref)

        # ------------------------------------------------------------------
        # 2. psql COPY FROM STDIN in CSV (inline `-f` with HEADER & multiline
        #    quoted record) and binary (piped raw PGCOPY bytes via `-c`).
        # ------------------------------------------------------------------
        csv_script = h.write_temp_script(
            f"stdin_csv_{proto_label}.sql",
            (
                f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv, HEADER true);\n"
                "id,v,n\n"
                "1,,10\n"
                '2,"",20\n'
                "3,é,30\n"
                '4,"a,b""c\n'
                'd",40\n'
                "\\.\n"
                f"INSERT INTO public.{h.in_table} VALUES (5, 'post_csv_script', 50);\n"
            ),
        )
        cs_nat = h.run_psql("native", proto_label, script_path=csv_script)
        cs_ref = h.run_psql("reference", proto_label, script_path=csv_script)
        assert_psql_ok(cs_nat, cs_ref, f"{proto_label}/stdin_csv_script")
        assert cs_nat["stdout"] == cs_ref["stdout"], (cs_nat["stdout"], cs_ref["stdout"])
        assert b"COPY 4\nINSERT 0 1\n" == cs_nat["stdout"]
        expected_csv_script = [
            ["1", None, "10"],
            ["2", "", "20"],
            ["3", "é", "30"],
            ["4", 'a,b"c\nd', "40"],
            ["5", "post_csv_script", "50"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_csv_script, f"{proto_label}/stdin_csv_script"
        )
        h.reset_in_table_s0(a_nat, a_ref)

        bin_stdin_payload = build_pgcopy_binary(
            [
                [("int4", 1), ("text", None), ("int4", 10)],
                [("int4", 2), ("text", ""), ("int4", 20)],
                [("int4", 3), ("text", "é"), ("int4", 30)],
            ]
        )
        bin_cmd = f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT binary)"
        bn_nat = h.run_psql("native", proto_label, command=bin_cmd, stdin_bytes=bin_stdin_payload)
        bn_ref = h.run_psql("reference", proto_label, command=bin_cmd, stdin_bytes=bin_stdin_payload)
        assert_psql_ok(bn_nat, bn_ref, f"{proto_label}/stdin_binary")
        assert bn_nat["stdout"] == b"COPY 3\n" and bn_ref["stdout"] == b"COPY 3\n"
        expected_bin_stdin = [
            ["1", None, "10"],
            ["2", "", "20"],
            ["3", "é", "30"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_bin_stdin, f"{proto_label}/stdin_binary"
        )
        h.mysql_checkpoint(f"after_psql_stdin_binary_{proto_label}")
        h.record_scenario(
            f"{proto_label}/psql_stdin_csv_and_binary",
            {
                "protocol": proto_label,
                "csv_script_rows": 4,
                "binary_stdin_bytes": len(bin_stdin_payload),
                "binary_stdin_rows": 3,
            },
        )
        h.reset_in_table_s0(a_nat, a_ref)

        # ------------------------------------------------------------------
        # 3. Dedicated PG18 `\.` rules: text file EOF marker vs PG18 CSV
        #    file literal `\.` data + single-column CSV COPY OUT `"\."`
        #    safeguard + CSV inline script quoted `"\."` / unquoted `\.`.
        # ------------------------------------------------------------------
        dot_file = h.write_temp_bytes(f"dot_data_{proto_label}.dat", b"before\n\\.\nafter\n")
        dot_file_q = format_psql_copy_path(dot_file)

        # 3a. Client text file: `\.` ends COPY IN text data (`COPY 1`).
        cmd_dot_txt = f"\\copy public.{h.dot_table} (v) FROM {dot_file_q} WITH (FORMAT text)"
        dt_nat = h.run_psql("native", proto_label, command=cmd_dot_txt)
        dt_ref = h.run_psql("reference", proto_label, command=cmd_dot_txt)
        assert_psql_ok(dt_nat, dt_ref, f"{proto_label}/dot_text_file")
        assert dt_nat["stdout"] == b"COPY 1\n" and dt_ref["stdout"] == b"COPY 1\n"
        h.assert_dot_table_equal(
            a_nat, b_nat, a_ref, b_ref, [["before"]], f"{proto_label}/dot_text_file"
        )
        h.clear_table(h.dot_table, a_nat, a_ref)

        # 3b. Client CSV file (PG18 rule!): unquoted `\.` is literal data (`COPY 3`).
        cmd_dot_csv = f"\\copy public.{h.dot_table} (v) FROM {dot_file_q} WITH (FORMAT csv)"
        dc_nat = h.run_psql("native", proto_label, command=cmd_dot_csv)
        dc_ref = h.run_psql("reference", proto_label, command=cmd_dot_csv)
        assert_psql_ok(dc_nat, dc_ref, f"{proto_label}/dot_csv_file")
        assert dc_nat["stdout"] == b"COPY 3\n" and dc_ref["stdout"] == b"COPY 3\n"
        expected_dot_3 = sorted_single_col_rows([["before"], ["\\."], ["after"]])
        h.assert_dot_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_dot_3, f"{proto_label}/dot_csv_file"
        )

        # Export single-column `dot_table` back in CSV and text via client `\copy TO`:
        # PG18 CSV must quote single-column `\.` as `"\."`; text must escape as `\\.`.
        dot_csv_out_nat = h.next_temp_path(f"dot_out_nat_{proto_label}.csv")
        dot_csv_out_ref = h.next_temp_path(f"dot_out_ref_{proto_label}.csv")
        dco_nat = h.run_psql(
            "native",
            proto_label,
            command=f"\\copy public.{h.dot_table} (v) TO {format_psql_copy_path(dot_csv_out_nat)} WITH (FORMAT csv)",
        )
        dco_ref = h.run_psql(
            "reference",
            proto_label,
            command=f"\\copy public.{h.dot_table} (v) TO {format_psql_copy_path(dot_csv_out_ref)} WITH (FORMAT csv)",
        )
        assert_psql_ok(dco_nat, dco_ref, f"{proto_label}/dot_csv_out")
        dco_nat_bytes = dot_csv_out_nat.read_bytes()
        dco_ref_bytes = dot_csv_out_ref.read_bytes()
        assert sorted(dco_nat_bytes.splitlines()) == [b'"\\."', b"after", b"before"], dco_nat_bytes
        assert sorted(dco_ref_bytes.splitlines()) == [b'"\\."', b"after", b"before"], dco_ref_bytes
        assert sorted_single_col_rows(parse_pgcopy_csv_rows(dco_nat_bytes)[1]) == expected_dot_3

        dot_txt_out_nat = h.next_temp_path(f"dot_out_nat_{proto_label}.txt")
        dot_txt_out_ref = h.next_temp_path(f"dot_out_ref_{proto_label}.txt")
        dto_nat = h.run_psql(
            "native",
            proto_label,
            command=f"\\copy public.{h.dot_table} (v) TO {format_psql_copy_path(dot_txt_out_nat)} WITH (FORMAT text)",
        )
        dto_ref = h.run_psql(
            "reference",
            proto_label,
            command=f"\\copy public.{h.dot_table} (v) TO {format_psql_copy_path(dot_txt_out_ref)} WITH (FORMAT text)",
        )
        assert_psql_ok(dto_nat, dto_ref, f"{proto_label}/dot_txt_out")
        dto_nat_bytes = dot_txt_out_nat.read_bytes()
        dto_ref_bytes = dot_txt_out_ref.read_bytes()
        assert sorted(dto_nat_bytes.splitlines()) == [b"\\\\.", b"after", b"before"], dto_nat_bytes
        assert sorted(dto_ref_bytes.splitlines()) == [b"\\\\.", b"after", b"before"], dto_ref_bytes
        assert sorted_single_col_rows(parse_pgcopy_text_rows(dto_nat_bytes)) == expected_dot_3
        h.clear_table(h.dot_table, a_nat, a_ref)

        # 3c. Inline CSV script (`-f`): quoted `"\."` is literal data, unquoted `\.`
        #     terminates the inline psql script block so trailing INSERT executes.
        csv_dot_script = h.write_temp_script(
            f"csv_dot_inline_{proto_label}.sql",
            (
                f"COPY public.{h.dot_table} (v) FROM STDIN WITH (FORMAT csv);\n"
                "before\n"
                '"\\."\n'
                "after\n"
                "\\.\n"
                f"INSERT INTO public.{h.dot_table} VALUES ('post_csv_inline');\n"
            ),
        )
        cdi_nat = h.run_psql("native", proto_label, script_path=csv_dot_script)
        cdi_ref = h.run_psql("reference", proto_label, script_path=csv_dot_script)
        assert_psql_ok(cdi_nat, cdi_ref, f"{proto_label}/dot_csv_inline_script")
        assert cdi_nat["stdout"] == b"COPY 3\nINSERT 0 1\n"
        assert cdi_ref["stdout"] == b"COPY 3\nINSERT 0 1\n"
        expected_dot_4 = sorted_single_col_rows(
            [["before"], ["\\."], ["after"], ["post_csv_inline"]]
        )
        h.assert_dot_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_dot_4, f"{proto_label}/dot_csv_inline_script"
        )
        h.mysql_checkpoint(f"after_psql_pg18_dot_rules_{proto_label}")
        h.clear_table(h.dot_table, a_nat, a_ref)

        # 3d. Multi-column CSV client file with both unquoted `\.` and quoted `"\."`.
        multi_dot_csv = h.write_temp_bytes(
            f"multi_dot_{proto_label}.csv", b'31,\\.,31\n32,"\\.",32\n'
        )
        cmd_multi_dot = (
            f"\\copy public.{h.in_table} (id, v, n) FROM "
            f"{format_psql_copy_path(multi_dot_csv)} WITH (FORMAT csv)"
        )
        md_nat = h.run_psql("native", proto_label, command=cmd_multi_dot)
        md_ref = h.run_psql("reference", proto_label, command=cmd_multi_dot)
        assert_psql_ok(md_nat, md_ref, f"{proto_label}/multi_col_csv_dot")
        assert md_nat["stdout"] == b"COPY 2\n" and md_ref["stdout"] == b"COPY 2\n"
        h.assert_in_table_equal(
            a_nat,
            b_nat,
            a_ref,
            b_ref,
            [["31", "\\.", "31"], ["32", "\\.", "32"], ["90", "base", "7"]],
            f"{proto_label}/multi_col_csv_dot",
        )
        h.reset_in_table_s0(a_nat, a_ref)
        h.record_scenario(
            f"{proto_label}/psql_pg18_dot_rules_text_vs_csv",
            {
                "protocol": proto_label,
                "text_file_dot_rows": 1,
                "csv_file_dot_rows": 3,
                "csv_single_col_out_quoted": True,
                "csv_inline_script_rows": 4,
                "csv_multi_col_dot_rows": 2,
            },
        )

        # ------------------------------------------------------------------
        # 4. psql `COPY ... TO STDOUT` raw byte stream capture & decoding
        #    across text, custom text, CSV, CSV HEADER+FORCE_QUOTE, binary,
        #    and zero-row queries.
        # ------------------------------------------------------------------
        ordered_q = f"SELECT id, v FROM public.{h.out_table} ORDER BY id"
        zero_q = f"SELECT id, v FROM public.{h.out_table} WHERE id < 0"
        stdout_cases = [
            ("text", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT text)", "text"),
            (
                "text_custom",
                f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT text, DELIMITER '|', NULL '<nil>', ENCODING 'UTF8')",
                "text_custom",
            ),
            ("csv", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT csv)", "csv"),
            (
                "csv_header_fq",
                f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT csv, HEADER true, FORCE_QUOTE (v))",
                "csv_header",
            ),
            ("binary", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT binary)", "binary"),
            ("zero_text", f"COPY ({zero_q}) TO STDOUT WITH (FORMAT text)", "zero_text"),
            (
                "zero_csv_header",
                f"COPY ({zero_q}) TO STDOUT WITH (FORMAT csv, HEADER true)",
                "zero_csv_header",
            ),
            ("zero_binary", f"COPY ({zero_q}) TO STDOUT WITH (FORMAT binary)", "zero_binary"),
        ]
        stdout_sizes: dict[str, int] = {}
        for slabel, ssql, kind in stdout_cases:
            so_nat = h.run_psql("native", proto_label, command=ssql, quiet=True)
            so_ref = h.run_psql("reference", proto_label, command=ssql, quiet=True)
            assert_psql_ok(so_nat, so_ref, f"{proto_label}/stdout_{slabel}")
            assert so_nat["stderr"] == b"" and so_ref["stderr"] == b""
            assert so_nat["stdout"] == so_ref["stdout"], (
                f"{proto_label}/stdout_{slabel} byte mismatch",
                so_nat["stdout"],
                so_ref["stdout"],
            )
            payload = so_nat["stdout"]
            stdout_sizes[slabel] = len(payload)
            if kind == "text":
                assert parse_pgcopy_text_rows(payload) == S0_OUT_ROWS
            elif kind == "text_custom":
                assert parse_pgcopy_text_rows(payload, delimiter="|", null_str="<nil>") == S0_OUT_ROWS
            elif kind == "csv":
                hdr, rows = parse_pgcopy_csv_rows(payload, has_header=False)
                assert hdr is None and rows == S0_OUT_ROWS
            elif kind == "csv_header":
                hdr, rows = parse_pgcopy_csv_rows(payload, has_header=True)
                assert hdr == ["id", "v"] and rows == S0_OUT_ROWS
            elif kind == "binary":
                assert parse_pgcopy_binary(payload, ["int4", "text"]) == S0_OUT_ROWS
            elif kind == "zero_text":
                assert payload == b""
            elif kind == "zero_csv_header":
                assert payload == b"id,v\n"
            elif kind == "zero_binary":
                assert payload == PGCOPY_HEADER + PGCOPY_TRAILER
        h.record_scenario(
            f"{proto_label}/psql_stdout_all_formats",
            {"protocol": proto_label, "stdout_byte_sizes": stdout_sizes},
        )

        # ------------------------------------------------------------------
        # 5. Client-side `\copy` to/from local temp files across ALL 3
        #    formats (text, CSV, binary), full table, reordered columns,
        #    legacy option syntax, column-subset DEFAULT, and file roundtrip.
        # ------------------------------------------------------------------
        # 5a. `\copy TO <file>` — read EVERY byte of every temp output file!
        file_out_sizes: dict[str, int] = {}
        ordered_file_cases = [
            ("text", f"({ordered_q})", "WITH (FORMAT text)", "text"),
            ("csv", f"({ordered_q})", "WITH (FORMAT csv)", "csv"),
            (
                "csv_header_fq",
                f"({ordered_q})",
                "WITH (FORMAT csv, HEADER true, FORCE_QUOTE (v))",
                "csv_header",
            ),
            ("binary", f"({ordered_q})", "WITH (FORMAT binary)", "binary"),
            ("zero_binary", f"({zero_q})", "WITH (FORMAT binary)", "zero_binary"),
        ]
        for flabel, src_expr, opts, kind in ordered_file_cases:
            nat_path = h.next_temp_path(f"out_nat_{flabel}_{proto_label}.dat")
            ref_path = h.next_temp_path(f"out_ref_{flabel}_{proto_label}.dat")
            fn_res = h.run_psql(
                "native",
                proto_label,
                command=f"\\copy {src_expr} TO {format_psql_copy_path(nat_path)} {opts}",
            )
            fr_res = h.run_psql(
                "reference",
                proto_label,
                command=f"\\copy {src_expr} TO {format_psql_copy_path(ref_path)} {opts}",
            )
            assert_psql_ok(fn_res, fr_res, f"{proto_label}/file_out_{flabel}")
            expected_tag = b"COPY 0\n" if kind == "zero_binary" else b"COPY 5\n"
            assert fn_res["stdout"] == expected_tag and fr_res["stdout"] == expected_tag
            nat_bytes = nat_path.read_bytes()
            ref_bytes = ref_path.read_bytes()
            assert nat_bytes == ref_bytes, (flabel, nat_bytes, ref_bytes)
            file_out_sizes[flabel] = len(nat_bytes)
            if kind == "text":
                assert parse_pgcopy_text_rows(nat_bytes) == S0_OUT_ROWS
            elif kind == "csv":
                assert parse_pgcopy_csv_rows(nat_bytes, has_header=False) == (None, S0_OUT_ROWS)
            elif kind == "csv_header":
                assert parse_pgcopy_csv_rows(nat_bytes, has_header=True) == (["id", "v"], S0_OUT_ROWS)
            elif kind == "binary":
                assert parse_pgcopy_binary(nat_bytes, ["int4", "text"]) == S0_OUT_ROWS
            elif kind == "zero_binary":
                assert nat_bytes == PGCOPY_HEADER + PGCOPY_TRAILER

        # Full table & reordered columns `(v, id)` via client `\copy TO <file>` in all 3 formats.
        s0_reordered = sorted([[r[1], r[0]] for r in S0_OUT_ROWS], key=lambda x: int(x[1] or "0"))
        for fmt in ("text", "csv", "binary"):
            tbl_nat_p = h.next_temp_path(f"tbl_nat_{fmt}_{proto_label}.dat")
            tbl_ref_p = h.next_temp_path(f"tbl_ref_{fmt}_{proto_label}.dat")
            tn = h.run_psql(
                "native",
                proto_label,
                command=f"\\copy public.{h.out_table} TO {format_psql_copy_path(tbl_nat_p)} WITH (FORMAT {fmt})",
            )
            tr = h.run_psql(
                "reference",
                proto_label,
                command=f"\\copy public.{h.out_table} TO {format_psql_copy_path(tbl_ref_p)} WITH (FORMAT {fmt})",
            )
            assert_psql_ok(tn, tr, f"{proto_label}/file_out_tbl_{fmt}")
            assert tn["stdout"] == b"COPY 5\n" and tr["stdout"] == b"COPY 5\n"
            for raw in (tbl_nat_p.read_bytes(), tbl_ref_p.read_bytes()):
                if fmt == "text":
                    dec = sorted(parse_pgcopy_text_rows(raw), key=lambda x: int(x[0] or "0"))
                elif fmt == "csv":
                    dec = sorted(parse_pgcopy_csv_rows(raw)[1], key=lambda x: int(x[0] or "0"))
                else:
                    dec = sorted(
                        parse_pgcopy_binary(raw, ["int4", "text"]), key=lambda x: int(x[0] or "0")
                    )
                assert dec == S0_OUT_ROWS, (fmt, dec)

            col_nat_p = h.next_temp_path(f"col_nat_{fmt}_{proto_label}.dat")
            col_ref_p = h.next_temp_path(f"col_ref_{fmt}_{proto_label}.dat")
            cn = h.run_psql(
                "native",
                proto_label,
                command=f"\\copy public.{h.out_table} (v, id) TO {format_psql_copy_path(col_nat_p)} WITH (FORMAT {fmt})",
            )
            cr = h.run_psql(
                "reference",
                proto_label,
                command=f"\\copy public.{h.out_table} (v, id) TO {format_psql_copy_path(col_ref_p)} WITH (FORMAT {fmt})",
            )
            assert_psql_ok(cn, cr, f"{proto_label}/file_out_cols_{fmt}")
            assert cn["stdout"] == b"COPY 5\n" and cr["stdout"] == b"COPY 5\n"
            for raw in (col_nat_p.read_bytes(), col_ref_p.read_bytes()):
                if fmt == "text":
                    dec = sorted(parse_pgcopy_text_rows(raw), key=lambda x: int(x[1] or "0"))
                elif fmt == "csv":
                    dec = sorted(parse_pgcopy_csv_rows(raw)[1], key=lambda x: int(x[1] or "0"))
                else:
                    dec = sorted(
                        parse_pgcopy_binary(raw, ["text", "int4"]), key=lambda x: int(x[1] or "0")
                    )
                assert dec == s0_reordered, (fmt, dec)

        # 5b. `\copy FROM <file>` across text, CSV, binary, legacy options, and DEFAULT column subset.
        f_txt = h.write_temp_bytes(
            f"in_txt_{proto_label}.txt",
            b"1\t\\N\t10\n2\t\t20\n" + "3\té\t30\n".encode("utf-8"),
        )
        f_txt_def = h.write_temp_bytes(f"in_txt_def_{proto_label}.txt", b"4\ttext_default\n")
        f_csv_hdr = h.write_temp_bytes(
            f"in_csv_hdr_{proto_label}.csv", b'id,v,n\n5,"a,b""c\nd",50\n'
        )
        f_csv_legacy = h.write_temp_bytes(
            f"in_csv_legacy_{proto_label}.csv", b"id,v,n\n6,legacy_csv,60\n"
        )
        f_csv_match = h.write_temp_bytes(
            f"in_csv_match_{proto_label}.csv", b"id,v,n\n7,header_matched,70\n"
        )
        f_bin_mod = h.write_temp_bytes(
            f"in_bin_mod_{proto_label}.bin",
            build_pgcopy_binary([[("int4", 8), ("text", "bin_modern"), ("int4", 80)]]),
        )
        f_bin_leg = h.write_temp_bytes(
            f"in_bin_leg_{proto_label}.bin",
            build_pgcopy_binary([[("int4", 9), ("text", "bin_legacy"), ("int4", 85)]]),
        )
        f_bin_def = h.write_temp_bytes(
            f"in_bin_def_{proto_label}.bin",
            build_pgcopy_binary([[("int4", 10), ("text", "bin_default")]]),
        )
        client_in_script = h.write_temp_script(
            f"client_in_all_{proto_label}.sql",
            "\n".join(
                [
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(f_txt)} WITH (FORMAT text)",
                    f"\\copy public.{h.in_table} (id, v) FROM {format_psql_copy_path(f_txt_def)} WITH (FORMAT text)",
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(f_csv_hdr)} WITH (FORMAT csv, HEADER true)",
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(f_csv_legacy)} CSV HEADER",
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(f_csv_match)} WITH (FORMAT csv, HEADER match)",
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(f_bin_mod)} WITH (FORMAT binary)",
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(f_bin_leg)} BINARY",
                    f"\\copy public.{h.in_table} (id, v) FROM {format_psql_copy_path(f_bin_def)} WITH (FORMAT binary)",
                ]
            )
            + "\n",
        )
        ci_nat = h.run_psql("native", proto_label, script_path=client_in_script)
        ci_ref = h.run_psql("reference", proto_label, script_path=client_in_script)
        assert_psql_ok(ci_nat, ci_ref, f"{proto_label}/client_files_in")
        expected_ci_stdout = (
            b"COPY 3\nCOPY 1\nCOPY 1\nCOPY 1\nCOPY 1\nCOPY 1\nCOPY 1\nCOPY 1\n"
        )
        assert ci_nat["stdout"] == expected_ci_stdout and ci_ref["stdout"] == expected_ci_stdout
        expected_client_files = [
            ["1", None, "10"],
            ["2", "", "20"],
            ["3", "é", "30"],
            ["4", "text_default", "7"],
            ["5", 'a,b"c\nd', "50"],
            ["6", "legacy_csv", "60"],
            ["7", "header_matched", "70"],
            ["8", "bin_modern", "80"],
            ["9", "bin_legacy", "85"],
            ["10", "bin_default", "7"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_client_files, f"{proto_label}/client_files_in"
        )
        h.mysql_checkpoint(f"after_psql_client_files_{proto_label}")
        h.reset_in_table_s0(a_nat, a_ref)

        # 5c. Bidirectional client file roundtrip: `\copy TO <file>` -> `\copy FROM <file>`
        #     across text, CSV, and binary into `mirror_table`.
        for fmt in ("text", "csv", "binary"):
            rt_nat_p = h.next_temp_path(f"rt_nat_{fmt}_{proto_label}.dat")
            rt_ref_p = h.next_temp_path(f"rt_ref_{fmt}_{proto_label}.dat")
            rt_nat_sql = h.write_temp_script(
                f"rt_nat_{fmt}_{proto_label}.sql",
                (
                    f"\\copy ({ordered_q}) TO {format_psql_copy_path(rt_nat_p)} WITH (FORMAT {fmt})\n"
                    f"\\copy public.{h.mirror_table} (id, v) FROM {format_psql_copy_path(rt_nat_p)} WITH (FORMAT {fmt})\n"
                ),
            )
            rt_ref_sql = h.write_temp_script(
                f"rt_ref_{fmt}_{proto_label}.sql",
                (
                    f"\\copy ({ordered_q}) TO {format_psql_copy_path(rt_ref_p)} WITH (FORMAT {fmt})\n"
                    f"\\copy public.{h.mirror_table} (id, v) FROM {format_psql_copy_path(rt_ref_p)} WITH (FORMAT {fmt})\n"
                ),
            )
            rn = h.run_psql("native", proto_label, script_path=rt_nat_sql)
            rr = h.run_psql("reference", proto_label, script_path=rt_ref_sql)
            assert_psql_ok(rn, rr, f"{proto_label}/file_roundtrip_{fmt}")
            assert rn["stdout"] == b"COPY 5\nCOPY 5\n" and rr["stdout"] == b"COPY 5\nCOPY 5\n"
            assert rt_nat_p.read_bytes() == rt_ref_p.read_bytes()
            for conn in (a_nat, b_nat, a_ref, b_ref):
                assert h.query_mirror_table(conn)["rows_text"] == S0_OUT_ROWS
            h.clear_table(h.mirror_table, a_nat, a_ref)

        h.record_scenario(
            f"{proto_label}/psql_client_copy_files_all_formats",
            {
                "protocol": proto_label,
                "file_out_byte_sizes": file_out_sizes,
                "client_in_rows": len(expected_client_files),
                "roundtrip_formats": ["text", "csv", "binary"],
            },
        )

        # ------------------------------------------------------------------
        # 6. Extended Query path in real `psql` (`\bind` + `\g`) for BOTH
        #    COPY IN (text + CSV) and COPY OUT (text, CSV HEADER, binary).
        # ------------------------------------------------------------------
        ext_in_script = h.write_temp_script(
            f"ext_bind_in_{proto_label}.sql",
            (
                f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT text)\n"
                "\\bind\n"
                "\\g\n"
                "71\text_text_1\t71\n"
                "72\t\\N\t72\n"
                "\\.\n"
                f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv, HEADER true)\n"
                "\\bind\n"
                "\\g\n"
                "id,v,n\n"
                '73,"ext,csv",73\n'
                '74,"",74\n'
                "\\.\n"
            ),
        )
        ei_nat = h.run_psql("native", proto_label, script_path=ext_in_script)
        ei_ref = h.run_psql("reference", proto_label, script_path=ext_in_script)
        assert_psql_ok(ei_nat, ei_ref, f"{proto_label}/extended_bind_in")
        assert ei_nat["stdout"] == b"COPY 2\nCOPY 2\n" and ei_ref["stdout"] == b"COPY 2\nCOPY 2\n"
        expected_ext = [
            ["71", "ext_text_1", "71"],
            ["72", None, "72"],
            ["73", "ext,csv", "73"],
            ["74", "", "74"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_ext, f"{proto_label}/extended_bind_in"
        )
        h.mysql_checkpoint(f"after_psql_extended_{proto_label}")
        h.reset_in_table_s0(a_nat, a_ref)

        ext_out_sizes: dict[str, int] = {}
        for elabel, opts, kind in (
            ("text", "WITH (FORMAT text)", "text"),
            ("csv_header", "WITH (FORMAT csv, HEADER true)", "csv_header"),
            ("binary", "WITH (FORMAT binary)", "binary"),
        ):
            ext_out_script = h.write_temp_script(
                f"ext_bind_out_{elabel}_{proto_label}.sql",
                f"COPY ({ordered_q}) TO STDOUT {opts}\n\\bind\n\\g\n",
            )
            eo_nat = h.run_psql("native", proto_label, script_path=ext_out_script, quiet=True)
            eo_ref = h.run_psql("reference", proto_label, script_path=ext_out_script, quiet=True)
            assert_psql_ok(eo_nat, eo_ref, f"{proto_label}/extended_bind_out_{elabel}")
            assert eo_nat["stdout"] == eo_ref["stdout"], (elabel, eo_nat["stdout"], eo_ref["stdout"])
            ext_out_sizes[elabel] = len(eo_nat["stdout"])
            if kind == "text":
                assert parse_pgcopy_text_rows(eo_nat["stdout"]) == S0_OUT_ROWS
            elif kind == "csv_header":
                assert parse_pgcopy_csv_rows(eo_nat["stdout"], has_header=True) == (
                    ["id", "v"],
                    S0_OUT_ROWS,
                )
            elif kind == "binary":
                assert parse_pgcopy_binary(eo_nat["stdout"], ["int4", "text"]) == S0_OUT_ROWS
        h.record_scenario(
            f"{proto_label}/psql_extended_bind_copy_in_and_out",
            {
                "protocol": proto_label,
                "extended_in_rows": 4,
                "extended_out_byte_sizes": ext_out_sizes,
            },
        )

        # ------------------------------------------------------------------
        # 7. Explicit transactions (`BEGIN`/`ROLLBACK` and `BEGIN`/`COMMIT`)
        #    with client `\copy FROM` inside `psql -f` scripts.
        # ------------------------------------------------------------------
        tx_rb_file = h.write_temp_bytes(
            f"tx_rb_{proto_label}.txt", b"21\ttx_rb_1\t21\n22\ttx_rb_2\t22\n"
        )
        tx_rb_script = h.write_temp_script(
            f"tx_rb_{proto_label}.sql",
            (
                "BEGIN;\n"
                f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(tx_rb_file)} WITH (FORMAT text)\n"
                "ROLLBACK;\n"
            ),
        )
        rb_nat = h.run_psql("native", proto_label, script_path=tx_rb_script)
        rb_ref = h.run_psql("reference", proto_label, script_path=tx_rb_script)
        assert_psql_ok(rb_nat, rb_ref, f"{proto_label}/tx_rollback")
        assert rb_nat["stdout"] == b"BEGIN\nCOPY 2\nROLLBACK\n"
        assert rb_ref["stdout"] == b"BEGIN\nCOPY 2\nROLLBACK\n"
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, S0_IN_ROWS, f"{proto_label}/tx_rollback"
        )

        tx_cm_file = h.write_temp_bytes(
            f"tx_cm_{proto_label}.bin",
            build_pgcopy_binary(
                [
                    [("int4", 31), ("text", "tx_commit_1"), ("int4", 31)],
                    [("int4", 32), ("text", None), ("int4", 32)],
                ]
            ),
        )
        tx_cm_script = h.write_temp_script(
            f"tx_cm_{proto_label}.sql",
            (
                "BEGIN;\n"
                f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(tx_cm_file)} WITH (FORMAT binary)\n"
                "COMMIT;\n"
            ),
        )
        cm_nat = h.run_psql("native", proto_label, script_path=tx_cm_script)
        cm_ref = h.run_psql("reference", proto_label, script_path=tx_cm_script)
        assert_psql_ok(cm_nat, cm_ref, f"{proto_label}/tx_commit")
        assert cm_nat["stdout"] == b"BEGIN\nCOPY 2\nCOMMIT\n"
        assert cm_ref["stdout"] == b"BEGIN\nCOPY 2\nCOMMIT\n"
        expected_tx_commit = [
            ["31", "tx_commit_1", "31"],
            ["32", None, "32"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_tx_commit, f"{proto_label}/tx_commit"
        )
        h.mysql_checkpoint(f"after_psql_tx_commit_{proto_label}")
        h.record_scenario(
            f"{proto_label}/psql_transactions_commit_and_rollback",
            {"protocol": proto_label, "rollback_verified": True, "commit_verified": True},
        )
        h.reset_in_table_s0(a_nat, a_ref)

        # ------------------------------------------------------------------
        # 8. ON_ERROR_STOP=1 error atomicity, in-session ROLLBACK recovery,
        #    and failed COPY OUT temporary artifact verification & deletion.
        # ------------------------------------------------------------------
        bad_bin_file = h.write_temp_bytes(f"bad_sig_{proto_label}.bin", b"BADSIGNATUR1234567890")
        bad_csv_hdr_file = h.write_temp_bytes(
            f"bad_hdr_{proto_label}.csv", b"wrong,v,n\n50,prefix,50\n"
        )
        fail_in_cases: list[tuple[str, str]] = [
            (
                "bad_int_inline",
                (
                    f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT text);\n"
                    "50\tprefix\t50\n"
                    "bad_int\tboom\t10\n"
                    "\\.\n"
                    f"INSERT INTO public.{h.in_table} VALUES (999, 'must_not_run', 99);\n"
                ),
            ),
            (
                "dup_pk_inline",
                (
                    f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT text);\n"
                    "50\tprefix\t50\n"
                    "90\tdup\t10\n"
                    "\\.\n"
                    f"INSERT INTO public.{h.in_table} VALUES (999, 'must_not_run', 99);\n"
                ),
            ),
            (
                "not_null_inline",
                (
                    f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT text);\n"
                    "50\tprefix\t50\n"
                    "51\tbad_null\t\\N\n"
                    "\\.\n"
                    f"INSERT INTO public.{h.in_table} VALUES (999, 'must_not_run', 99);\n"
                ),
            ),
            (
                "check_violation_inline",
                (
                    f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT text);\n"
                    "50\tprefix\t50\n"
                    "51\tbad_chk\t-1\n"
                    "\\.\n"
                    f"INSERT INTO public.{h.in_table} VALUES (999, 'must_not_run', 99);\n"
                ),
            ),
            (
                "csv_header_match_file",
                (
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(bad_csv_hdr_file)} "
                    "WITH (FORMAT csv, HEADER match)\n"
                    f"INSERT INTO public.{h.in_table} VALUES (999, 'must_not_run', 99);\n"
                ),
            ),
            (
                "binary_bad_signature_file",
                (
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(bad_bin_file)} "
                    "WITH (FORMAT binary)\n"
                    f"INSERT INTO public.{h.in_table} VALUES (999, 'must_not_run', 99);\n"
                ),
            ),
        ]
        fail_in_summary: dict[str, dict[str, int]] = {}
        for flabel, fsql in fail_in_cases:
            fscript = h.write_temp_script(f"fail_in_{flabel}_{proto_label}.sql", fsql)
            fn = h.run_psql("native", proto_label, script_path=fscript, on_error_stop=True)
            fr = h.run_psql("reference", proto_label, script_path=fscript, on_error_stop=True)
            assert_psql_failed(fn, fr, 3, f"{proto_label}/fail_in_{flabel}")
            h.assert_in_table_equal(
                a_nat, b_nat, a_ref, b_ref, S0_IN_ROWS, f"{proto_label}/fail_in_{flabel}"
            )
            fail_in_summary[flabel] = {
                "native_rc": fn["returncode"],
                "reference_rc": fr["returncode"],
            }

        # 8b. In-session transaction recovery (without ON_ERROR_STOP):
        #     BEGIN -> failing \copy -> aborted SELECT -> ROLLBACK -> succeeding \copy.
        bad_txt_file = h.write_temp_bytes(
            f"tx_err_bad_{proto_label}.txt", b"50\tprefix\t50\nbad_int\tboom\t10\n"
        )
        good_rec_file = h.write_temp_bytes(
            f"tx_err_good_{proto_label}.txt", b"60\trecovered_in_session\t60\n"
        )
        rec_script = h.write_temp_script(
            f"in_session_recovery_{proto_label}.sql",
            (
                "BEGIN;\n"
                f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(bad_txt_file)} WITH (FORMAT text)\n"
                "SELECT 1;\n"
                "ROLLBACK;\n"
                f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(good_rec_file)} WITH (FORMAT text)\n"
            ),
        )
        rec_nat = h.run_psql("native", proto_label, script_path=rec_script, on_error_stop=False)
        rec_ref = h.run_psql("reference", proto_label, script_path=rec_script, on_error_stop=False)
        assert_psql_ok(rec_nat, rec_ref, f"{proto_label}/in_session_recovery")
        for side, out in (("native", rec_nat), ("reference", rec_ref)):
            assert "current transaction is aborted" in out["stderr_text"].lower(), (
                side,
                out["stderr_text"],
            )
            assert b"COPY 1\n" in out["stdout"], (side, out["stdout"])
        h.assert_in_table_equal(
            a_nat,
            b_nat,
            a_ref,
            b_ref,
            [["60", "recovered_in_session", "60"], ["90", "base", "7"]],
            f"{proto_label}/in_session_recovery",
        )
        h.reset_in_table_s0(a_nat, a_ref)

        # 8c. Failed COPY OUT temp artifacts: verify non-zero exit AND delete
        #     any created/partial output artifacts (never treat partial output as success).
        failed_artifact_records: dict[str, dict[str, Any]] = {}
        for olabel, copy_src in (
            ("div_zero", "(SELECT 1::int4 / 0::int4)"),
            ("missing_table", "public.no_such_copy_tbl_29"),
        ):
            nat_art = h.next_temp_path(f"failed_out_nat_{olabel}_{proto_label}.txt")
            ref_art = h.next_temp_path(f"failed_out_ref_{olabel}_{proto_label}.txt")
            nat_fscript = h.write_temp_script(
                f"fail_out_nat_{olabel}_{proto_label}.sql",
                f"\\copy {copy_src} TO {format_psql_copy_path(nat_art)} WITH (FORMAT text)\n",
            )
            ref_fscript = h.write_temp_script(
                f"fail_out_ref_{olabel}_{proto_label}.sql",
                f"\\copy {copy_src} TO {format_psql_copy_path(ref_art)} WITH (FORMAT text)\n",
            )
            fon = h.run_psql("native", proto_label, script_path=nat_fscript, on_error_stop=True)
            for_ = h.run_psql("reference", proto_label, script_path=ref_fscript, on_error_stop=True)
            assert_psql_failed(fon, for_, 3, f"{proto_label}/fail_out_{olabel}")

            nat_existed = nat_art.exists()
            ref_existed = ref_art.exists()
            if nat_existed:
                nat_art.unlink()
            if ref_existed:
                ref_art.unlink()
            assert not nat_art.exists() and not ref_art.exists()
            failed_artifact_records[olabel] = {
                "native_existed_before_delete": nat_existed,
                "reference_existed_before_delete": ref_existed,
                "deleted_after_failure": True,
            }

        # Multi-step failing script that writes an earlier artifact before failing:
        # fail cleanly (exit 3) and explicitly delete the failed script's artifacts.
        partial_nat = h.next_temp_path(f"failed_script_step1_nat_{proto_label}.txt")
        partial_nat2 = h.next_temp_path(f"failed_script_step2_nat_{proto_label}.txt")
        partial_ref = h.next_temp_path(f"failed_script_step1_ref_{proto_label}.txt")
        partial_ref2 = h.next_temp_path(f"failed_script_step2_ref_{proto_label}.txt")
        partial_nat_script = h.write_temp_script(
            f"fail_multi_out_nat_{proto_label}.sql",
            (
                f"\\copy (SELECT id, v FROM public.{h.out_table} WHERE id = 1) "
                f"TO {format_psql_copy_path(partial_nat)} WITH (FORMAT text)\n"
                f"\\copy (SELECT 1::int4 / 0::int4) "
                f"TO {format_psql_copy_path(partial_nat2)} WITH (FORMAT text)\n"
            ),
        )
        partial_ref_script = h.write_temp_script(
            f"fail_multi_out_ref_{proto_label}.sql",
            (
                f"\\copy (SELECT id, v FROM public.{h.out_table} WHERE id = 1) "
                f"TO {format_psql_copy_path(partial_ref)} WITH (FORMAT text)\n"
                f"\\copy (SELECT 1::int4 / 0::int4) "
                f"TO {format_psql_copy_path(partial_ref2)} WITH (FORMAT text)\n"
            ),
        )
        pmn = h.run_psql("native", proto_label, script_path=partial_nat_script, on_error_stop=True)
        pmr = h.run_psql("reference", proto_label, script_path=partial_ref_script, on_error_stop=True)
        assert_psql_failed(pmn, pmr, 3, f"{proto_label}/fail_multi_out")
        assert partial_nat.exists() and partial_ref.exists()
        assert partial_nat.read_bytes() == b"1\t\\N\n"
        assert partial_ref.read_bytes() == b"1\t\\N\n"
        for art in (partial_nat, partial_nat2, partial_ref, partial_ref2):
            if art.exists():
                art.unlink()
            assert not art.exists()
        failed_artifact_records["multi_step_partial"] = {"deleted_after_failure": True}

        h.assert_out_table_s0(b_nat, b_ref, f"{proto_label}/after_errors")
        h.mysql_checkpoint(f"after_psql_errors_{proto_label}")
        h.record_scenario(
            f"{proto_label}/psql_on_error_stop_recovery_and_failed_artifacts",
            {
                "protocol": proto_label,
                "fail_in_cases": fail_in_summary,
                "in_session_recovery_ok": True,
                "failed_artifacts": failed_artifact_records,
            },
        )

        # ------------------------------------------------------------------
        # 9. Server-side file / PROGRAM access is NEVER granted (AsterSQL
        #    only; never executed against PG18 reference), contrasted with
        #    client-side `\copy` succeeding on the very same local file.
        # ------------------------------------------------------------------
        existing_local = h.write_temp_bytes(
            f"server_vs_client_{proto_label}.txt", b"88\tclient_only_ok\t88\n"
        )
        forbidden_out = h.next_temp_path(f"forbidden_server_out_{proto_label}.txt")
        assert not forbidden_out.exists()
        boundary_cmds = [
            (
                "server_file_out",
                f"COPY public.{h.out_table} TO {format_psql_copy_path(forbidden_out)}",
            ),
            (
                "server_file_in",
                f"COPY public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(existing_local)}",
            ),
            ("server_program_out", f"COPY public.{h.out_table} TO PROGRAM 'true'"),
            ("server_program_in", f"COPY public.{h.in_table} FROM PROGRAM 'true'"),
            ("copy_where_in", f"COPY public.{h.in_table} FROM STDIN WHERE id > 0"),
        ]
        boundary_results: dict[str, int] = {}
        for blabel, bsql in boundary_cmds:
            bscript = h.write_temp_script(f"boundary_{blabel}_{proto_label}.sql", bsql + ";\n")
            bres = h.run_psql("native", proto_label, script_path=bscript, on_error_stop=True)
            assert bres["returncode"] == 3, (blabel, bres)
            assert bres["stderr_text"].strip(), (blabel, bres)
            boundary_results[blabel] = bres["returncode"]
        assert not forbidden_out.exists(), "forbidden server-side COPY TO created a file!"
        assert h.query_in_table(a_nat)["rows_text"] == S0_IN_ROWS
        assert h.query_in_table(b_nat)["rows_text"] == S0_IN_ROWS

        # Now prove client-side `\copy` works on that same local file via STDIN!
        cl_res = h.run_psql(
            "native",
            proto_label,
            command=(
                f"\\copy public.{h.in_table} (id, v, n) FROM "
                f"{format_psql_copy_path(existing_local)} WITH (FORMAT text)"
            ),
        )
        assert cl_res["returncode"] == 0, cl_res
        assert cl_res["stdout"] == b"COPY 1\n"
        assert h.query_in_table(b_nat)["rows_text"] == [
            ["88", "client_only_ok", "88"],
            ["90", "base", "7"],
        ]
        h.reset_in_table_s0(a_nat, a_ref)
        h.record_scenario(
            f"{proto_label}/psql_server_file_and_program_rejected",
            {
                "protocol": proto_label,
                "rejected_server_boundaries": boundary_results,
                "forbidden_file_created": False,
                "client_slash_copy_succeeded": True,
            },
        )

        # ------------------------------------------------------------------
        # 10. Fresh observer A2 + fresh psql session after closing A.
        # ------------------------------------------------------------------
        h.close_conn(a_nat)
        h.close_conn(a_ref)
        a2_nat = h.open_observer("native", proto_label, expected_full_proto)
        a2_ref = h.open_observer("reference", proto_label, expected_full_proto)
        try:
            a2_out_nat = h.next_temp_path(f"a2_nat_{proto_label}.bin")
            a2_out_ref = h.next_temp_path(f"a2_ref_{proto_label}.bin")
            a2_in_file = h.write_temp_bytes(f"a2_in_{proto_label}.txt", b"70\ta2_psql\t70\n")
            a2_nat_script = h.write_temp_script(
                f"a2_nat_{proto_label}.sql",
                (
                    f"\\copy ({ordered_q}) TO {format_psql_copy_path(a2_out_nat)} WITH (FORMAT binary)\n"
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(a2_in_file)} WITH (FORMAT text)\n"
                ),
            )
            a2_ref_script = h.write_temp_script(
                f"a2_ref_{proto_label}.sql",
                (
                    f"\\copy ({ordered_q}) TO {format_psql_copy_path(a2_out_ref)} WITH (FORMAT binary)\n"
                    f"\\copy public.{h.in_table} (id, v, n) FROM {format_psql_copy_path(a2_in_file)} WITH (FORMAT text)\n"
                ),
            )
            r_a2_nat = h.run_psql("native", proto_label, script_path=a2_nat_script)
            r_a2_ref = h.run_psql("reference", proto_label, script_path=a2_ref_script)
            assert_psql_ok(r_a2_nat, r_a2_ref, f"{proto_label}/a2_fresh")
            assert r_a2_nat["stdout"] == b"COPY 5\nCOPY 1\n"
            assert r_a2_ref["stdout"] == b"COPY 5\nCOPY 1\n"
            a2_bytes = a2_out_nat.read_bytes()
            assert a2_bytes == a2_out_ref.read_bytes()
            assert parse_pgcopy_binary(a2_bytes, ["int4", "text"]) == S0_OUT_ROWS
            h.assert_in_table_equal(
                a2_nat,
                b_nat,
                a2_ref,
                b_ref,
                [["70", "a2_psql", "70"], ["90", "base", "7"]],
                f"{proto_label}/a2_fresh",
            )
            h.reset_in_table_s0(a2_nat, a2_ref)
            h.assert_out_table_s0(b_nat, b_ref, f"{proto_label}/a2_fresh_out")
            h.record_scenario(
                f"{proto_label}/psql_fresh_connection_a2_and_cleanup",
                {"protocol": proto_label, "a2_binary_out_bytes": len(a2_bytes)},
            )
        finally:
            h.close_conn(a2_nat)
            h.close_conn(a2_ref)
    finally:
        h.close_conn(a_nat)
        h.close_conn(b_nat)
        h.close_conn(a_ref)
        h.close_conn(b_ref)


def run_self_test() -> None:
    """Offline pure-Python verification of psql version parsing, env isolation, and codecs."""
    v186 = parse_psql_version("psql (PostgreSQL) 18.6\n")
    assert v186["psql_major"] == 18 and v186["psql_minor"] == 6
    assert v186["psql_is_18_6"] is True and v186["psql_is_18_4"] is False

    v184 = parse_psql_version("psql (PostgreSQL) 18.4 (Homebrew)\n")
    assert v184["psql_major"] == 18 and v184["psql_minor"] == 4
    assert v184["psql_is_18_4"] is True and v184["psql_is_18_6"] is False

    for bad in ("psql (PostgreSQL) 17.4", "psql (PostgreSQL) 19.0", "not psql"):
        try:
            parse_psql_version(bad)
        except AssertionError:
            pass
        else:
            raise AssertionError(f"expected parse_psql_version to reject {bad!r}")

    dirty_env = {
        "PATH": "/usr/bin",
        "PGHOST": "evil.example",
        "PGPASSWORD": "secret",
        "PGDATABASE": "other",
        "PGSSLMODE": "verify-full",
    }
    nat_env = build_psql_env("native", "3.2", pg_port=54321, database="db29", base_env=dirty_env)
    assert nat_env["PGHOST"] == "127.0.0.1"
    assert nat_env["PGPORT"] == "54321"
    assert nat_env["PGDATABASE"] == "db29"
    assert nat_env["PGMINPROTOCOLVERSION"] == "3.2"
    assert nat_env["PGMAXPROTOCOLVERSION"] == "3.2"
    assert "PGPASSWORD" not in nat_env
    assert nat_env["LC_ALL"] == "C"

    ref_env = build_psql_env("reference", "3.0", base_env=dirty_env)
    assert "PGHOST" not in ref_env and "PGPASSWORD" not in ref_env and "PGDATABASE" not in ref_env
    assert ref_env["PGMINPROTOCOLVERSION"] == "3.0"
    assert ref_env["PGMAXPROTOCOLVERSION"] == "3.0"

    assert format_psql_copy_path(Path("/tmp/a'b/c.csv")) == "'/tmp/a''b/c.csv'"

    assert sorted_single_col_rows(parse_pgcopy_csv_rows(b'"\\."\nafter\nbefore\n')[1]) == [
        ["\\."],
        ["after"],
        ["before"],
    ]
    assert sorted_single_col_rows(parse_pgcopy_text_rows(b"\\\\.\nafter\nbefore\n")) == [
        ["\\."],
        ["after"],
        ["before"],
    ]

    secret = "postgres://u:pw_secret@127.0.0.1:5432/refdb"
    redacted = _sanitize_value({"dsn": secret, "err": f"error via {secret}"}, (secret,))
    assert secret not in json.dumps(redacted)
    print("pg_copy_psql.py --self-test ok", flush=True)


def main() -> None:
    if len(sys.argv) == 2 and sys.argv[1] == "--self-test":
        run_self_test()
        return

    assert len(sys.argv) == 8, (
        "usage: pg_copy_psql.py <pg_port> <database> <evidence_dir> "
        "<in_table> <out_table> <mirror_table> <dot_table>"
    )
    pg_port = int(sys.argv[1])
    database = sys.argv[2]
    evidence_dir = Path(sys.argv[3])
    in_table = sys.argv[4]
    out_table = sys.argv[5]
    mirror_table = sys.argv[6]
    dot_table = sys.argv[7]

    for ident in (database, in_table, out_table, mirror_table, dot_table):
        assert ident.replace("_", "").isalnum(), f"invalid identifier: {ident!r}"

    harness = PsqlCopyHarness(
        pg_port=pg_port,
        database=database,
        evidence_dir=evidence_dir,
        in_table=in_table,
        out_table=out_table,
        mirror_table=mirror_table,
        dot_table=dot_table,
    )
    cleanup_errors: list[str] = []
    temp_dir_removed = False
    try:
        for proto_label, expected_full_proto in PROTOCOLS:
            run_protocol_suite(harness, proto_label, expected_full_proto)
    finally:
        cleanup_errors, temp_dir_removed = harness.cleanup_all()
        harness.write_evidence(cleanup_errors, temp_dir_removed)

    assert temp_dir_removed, "temporary psql file directory was not removed"
    assert not cleanup_errors, f"cleanup errors occurred: {cleanup_errors}"
    v = harness._versions
    print(
        f"pg_copy_29 ok: psql={v.get('psql_version')} ({v.get('psql_realpath')}) "
        f"native={v.get('native_server_version')} "
        f"reference={v.get('reference_server_version')} "
        f"(psql_is_18_4={v.get('psql_is_18_4')}, psql_is_18_6={v.get('psql_is_18_6')}, "
        f"ref_is_18_4={v.get('reference_is_18_4')}, ref_is_18_6={v.get('reference_is_18_6')}, "
        f"exact_18_6_verified={v.get('exact_18_6_verified')}) "
        f"invocations={harness._psql_invocations} scenarios={len(harness._scenarios)} "
        f"checkpoints={len(harness._checkpoints)}",
        flush=True,
    )


if __name__ == "__main__":
    main()
