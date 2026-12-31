# Copyright 2026 AsterSQL.
"""Task 31: RealTiKV bidirectional COPY persistence & dual-protocol readback harness.

Orchestrates an isolated, disposable TiUP playground (`--mode tikv-slim`) with a
unique tag and dynamic free ports, launches real AsterSQL Server worker processes
connected to that RealTiKV cluster via `TiKVDriver::Open` +
`CanonicalSessionFactory::from_tikv_store` (NEVER MockTiKV), and runs real
external libpq 18 COPY IN/OUT (text, CSV, binary; protocols 3.0 & 3.2; Simple &
Extended) plus same-server MySQL TCP readback across client disconnect/reconnect
and full server process restart.

Guaranteed cleanup on normal exit, assertion failure, exception, or SIGINT/SIGTERM:
stops owned workers and TiUP playground, verifies PD endpoint is unreachable and
all owned ports are closed, and removes ONLY the owned TiUP tag data directory.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import random
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import time
from typing import Any
import urllib.request

sys.dont_write_bytecode = True

_HERE = Path(__file__).resolve().parent
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

from pg_copy_libpq import (  # noqa: E402
    CONNECTION_OK,
    PGCOPY_HEADER,
    PGCOPY_TRAILER,
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PQTRANS_IDLE,
    PQTRANS_INERROR,
    PQTRANS_INTRANS,
    S0_IN_ROWS,
    S0_OUT_ROWS,
    LibpqCopyClient,
    _sanitize_value,
    build_pgcopy_binary,
    parse_pgcopy_binary,
    parse_pgcopy_csv_rows,
    parse_pgcopy_text_rows,
    split_chunks,
)

TAG_PREFIX = "pg-copy-31-"
EXPECTED_SCENARIO_COUNT = 10
REPLY_PREFIX = "PG_COPY_31_REPLY "
PLAYGROUND_BASE_PORTS = (2379, 2380, 20160, 20180, 9090, 12020, 3000)


def is_port_free(port: int) -> bool:
    """Return True if 127.0.0.1:<port> can be bound right now."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            sock.bind(("127.0.0.1", port))
            return True
        except OSError:
            return False


def is_port_listening(port: int) -> bool:
    """Return True if a TCP connect to 127.0.0.1:<port> succeeds."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.settimeout(0.5)
        return sock.connect_ex(("127.0.0.1", port)) == 0


def reserve_playground_offset() -> tuple[int, list[int]]:
    """Find a collision-free TiUP `--port-offset` where all default ports are free."""
    for _ in range(200):
        offset = random.randrange(10000, 30000)
        ports = [base + offset for base in PLAYGROUND_BASE_PORTS]
        if len(set(ports)) != len(ports):
            continue
        reservations: list[socket.socket] = []
        try:
            for port in ports:
                sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                sock.bind(("127.0.0.1", port))
                reservations.append(sock)
            return (offset, ports)
        except OSError:
            pass
        finally:
            for sock in reservations:
                sock.close()
    raise RuntimeError("failed to find free dynamic port offset for isolated TiUP playground")


def reserve_free_ports(count: int, exclude: set[int] | None = None) -> list[int]:
    """Reserve `count` distinct free ephemeral TCP ports on 127.0.0.1."""
    blocked = set(exclude or ())
    for _ in range(100):
        reservations: list[socket.socket] = []
        chosen: list[int] = []
        try:
            for _ in range(count):
                sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                sock.bind(("127.0.0.1", 0))
                port = int(sock.getsockname()[1])
                reservations.append(sock)
                if port in blocked or port in chosen:
                    chosen = []
                    break
                chosen.append(port)
            if len(chosen) == count:
                return chosen
        finally:
            for sock in reservations:
                sock.close()
    raise RuntimeError(f"failed to reserve {count} distinct free TCP ports")


def build_tikv_config_toml(kv_status_port: int) -> str:
    """Minimal isolated TiKV config avoiding host disk/RAM reservation failures."""
    return (
        "[server]\n"
        f'status-addr = "127.0.0.1:{kv_status_port}"\n'
        "[storage]\n"
        'reserve-space = "0GB"\n'
        "[rocksdb.defaultcf]\n"
        'block-cache-size = "64MB"\n'
    )


def tiup_home_dir() -> Path:
    return Path(os.environ.get("TIUP_HOME") or (Path.home() / ".tiup"))


def resolve_tiup_binary() -> str:
    candidates = [
        os.environ.get("TIUP_BIN"),
        shutil.which("tiup"),
        str(tiup_home_dir() / "bin" / "tiup"),
    ]
    for cand in candidates:
        if cand and os.path.isfile(cand) and os.access(cand, os.X_OK):
            return cand
    raise RuntimeError(
        "tiup binary is required for RealTiKV persistence verification (no skip, no MockTiKV); "
        "install TiUP or set TIUP_BIN"
    )


def resolve_tikv_version() -> str | None:
    """Pick an explicit TiKV version if configured or locally cached in TiUP."""
    explicit = os.environ.get("PG_COPY_31_TIKV_VERSION")
    if explicit:
        return explicit.strip()
    tikv_dir = tiup_home_dir() / "components" / "tikv"
    if tikv_dir.is_dir():
        installed = sorted(
            [p.name for p in tikv_dir.iterdir() if p.is_dir() and p.name.startswith("v")],
            reverse=True,
        )
        for preferred in ("v8.5.8", "v8.5.1"):
            if preferred in installed:
                return preferred
        if installed:
            return installed[0]
    return None


def is_owned_data_dir(data_dir: Path, tag: str) -> bool:
    """Safety guard: only permit deleting `<tiup_home>/data/pg-copy-31-...`."""
    if not tag.startswith(TAG_PREFIX):
        return False
    expected = (tiup_home_dir() / "data" / tag).resolve()
    try:
        actual = data_dir.resolve()
    except OSError:
        return False
    return actual == expected and actual.name == tag


def http_get_json(port: int, path: str, timeout: float = 2.0) -> Any:
    url = f"http://127.0.0.1:{port}{path}"
    with urllib.request.urlopen(url, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def is_pd_unreachable(pd_port: int) -> bool:
    """Verify PD HTTP endpoint is genuinely unreachable after teardown."""
    try:
        with urllib.request.urlopen(
            f"http://127.0.0.1:{pd_port}/pd/api/v1/version", timeout=1.5
        ) as resp:
            _ = resp.read()
            return False
    except Exception:
        return not is_port_listening(pd_port)


def stop_process_group(
    proc: subprocess.Popen[Any] | None,
    primary_sig: int = signal.SIGTERM,
    timeout: float = 30.0,
) -> int | None:
    """Stop an owned child process group cleanly, escalating to SIGKILL if needed."""
    if proc is None:
        return None
    if proc.poll() is not None:
        return proc.returncode
    try:
        os.killpg(proc.pid, primary_sig)
    except ProcessLookupError:
        return proc.poll()
    try:
        return proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        pass
    if primary_sig != signal.SIGTERM:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            return proc.poll()
        try:
            return proc.wait(timeout=10.0)
        except subprocess.TimeoutExpired:
            pass
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    return proc.wait(timeout=10.0)


def git_head_sha() -> str:
    try:
        out = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
        return out or "unknown"
    except Exception:
        return "unknown"


class RealTiKVWorker:
    """Manages one AsterSQL Server OS process connected to the owned RealTiKV PD."""

    def __init__(
        self,
        test_binary: str,
        pd_addr: str,
        generation: int,
        evidence_dir: Path,
        excluded_ports: set[int],
    ) -> None:
        self.test_binary = test_binary
        self.pd_addr = pd_addr
        self.generation = generation
        self.evidence_dir = evidence_dir
        self.pg_port, self.mysql_port, self.status_port = reserve_free_ports(3, excluded_ports)
        self.ready_file = evidence_dir / f"worker-gen{generation}-ready.json"
        self.stdout_log_path = evidence_dir / f"worker-gen{generation}.stdout.log"
        self.stderr_log_path = evidence_dir / f"worker-gen{generation}.stderr.log"
        self._stderr_file = self.stderr_log_path.open("w", encoding="utf-8")
        self._stdout_log = self.stdout_log_path.open("w", encoding="utf-8")
        self.proc: subprocess.Popen[str] | None = None
        self.ready_info: dict[str, Any] = {}
        self.stopped = False

    def start(self, timeout: float = 120.0) -> dict[str, Any]:
        env = os.environ.copy()
        env.update(
            {
                "PG_COPY_31_WORKER": "1",
                "PG_COPY_31_PD": self.pd_addr,
                "PG_COPY_31_PG_PORT": str(self.pg_port),
                "PG_COPY_31_MYSQL_PORT": str(self.mysql_port),
                "PG_COPY_31_STATUS_PORT": str(self.status_port),
                "PG_COPY_31_READY_FILE": str(self.ready_file),
                "PG_COPY_31_GENERATION": str(self.generation),
            }
        )
        cmd = [
            self.test_binary,
            "pg_client_integration_test::pg_copy_31",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ]
        self.proc = subprocess.Popen(
            cmd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self._stderr_file,
            text=True,
            bufsize=1,
            start_new_session=True,
        )
        deadline = time.monotonic() + timeout
        while not self.ready_file.is_file():
            if self.proc.poll() is not None:
                raise RuntimeError(
                    f"RealTiKV worker gen{self.generation} exited early with code "
                    f"{self.proc.returncode}:\n{self._tail_stderr()}"
                )
            if time.monotonic() > deadline:
                raise RuntimeError(
                    f"RealTiKV worker gen{self.generation} readiness timeout after {timeout}s:\n"
                    f"{self._tail_stderr()}"
                )
            time.sleep(0.1)
        self.ready_info = json.loads(self.ready_file.read_text(encoding="utf-8"))
        assert self.ready_info.get("pid") == self.proc.pid, self.ready_info
        assert self.ready_info.get("has_real_client_runtime") is True, self.ready_info
        assert int(self.ready_info.get("cluster_id", 0)) > 0, self.ready_info
        assert int(self.ready_info.get("pg_port", 0)) == self.pg_port, self.ready_info
        assert int(self.ready_info.get("mysql_port", 0)) == self.mysql_port, self.ready_info
        return self.ready_info

    def _tail_stderr(self, max_chars: int = 4000) -> str:
        self._stderr_file.flush()
        try:
            text = self.stderr_log_path.read_text(encoding="utf-8", errors="replace")
            return text[-max_chars:]
        except OSError:
            return "<stderr unavailable>"

    def _rpc(self, payload: dict[str, Any]) -> dict[str, Any]:
        assert self.proc is not None and not self.stopped, "worker not running"
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self.proc.stdin.write(json.dumps(payload, separators=(",", ":")) + "\n")
        self.proc.stdin.flush()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                rc = self.proc.wait(timeout=10)
                raise RuntimeError(
                    f"RealTiKV worker gen{self.generation} closed stdout unexpectedly "
                    f"(op={payload.get('op')}, exit={rc}):\n{self._tail_stderr()}"
                )
            self._stdout_log.write(line)
            self._stdout_log.flush()
            if line.startswith(REPLY_PREFIX):
                reply = json.loads(line[len(REPLY_PREFIX) :])
                assert reply.get("ok") is True, (payload, reply)
                return reply

    def mysql_query(self, sql: str) -> list[list[str | None]]:
        reply = self._rpc({"op": "mysql_query", "sql": sql})
        return reply["rows"]

    def resources(self) -> dict[str, Any]:
        return self._rpc({"op": "resources"})

    def stop(self) -> dict[str, Any]:
        if self.proc is None or self.stopped:
            return {}
        reply: dict[str, Any] = {}
        try:
            if self.proc.poll() is None:
                reply = self._rpc({"op": "stop"})
                rc = self.proc.wait(timeout=30)
                assert rc == 0, f"worker gen{self.generation} exited {rc}:\n{self._tail_stderr()}"
        finally:
            self.stopped = True
            stop_process_group(self.proc, signal.SIGTERM, timeout=15.0)
            self._stderr_file.close()
            self._stdout_log.close()
        deadline = time.monotonic() + 10.0
        while (is_port_listening(self.pg_port) or is_port_listening(self.mysql_port)) and (
            time.monotonic() < deadline
        ):
            time.sleep(0.1)
        assert not is_port_listening(self.pg_port), f"worker gen{self.generation} PG port still open"
        assert not is_port_listening(self.mysql_port), (
            f"worker gen{self.generation} MySQL port still open"
        )
        return reply

    def force_cleanup(self) -> None:
        if self.proc is not None and not self.stopped:
            try:
                if self.proc.stdin:
                    self.proc.stdin.close()
            except OSError:
                pass
            stop_process_group(self.proc, signal.SIGTERM, timeout=15.0)
            self.stopped = True
        for fh in (self._stderr_file, self._stdout_log):
            if not fh.closed:
                fh.close()


class RealTiKVCopyHarness:
    """Runs Task 31 RealTiKV persistence & dual-protocol (PG + MySQL) readback suite."""

    def __init__(self, test_binary: str, evidence_dir: Path) -> None:
        self.test_binary = test_binary
        self.evidence_dir = evidence_dir
        self.evidence_dir.mkdir(parents=True, exist_ok=True)
        self.nonce = secrets.token_hex(4)
        self.tag = f"{TAG_PREFIX}{os.getpid()}-{self.nonce}"
        self.database = f"pg_copy_31_{os.getpid()}_{self.nonce}"
        self.in_table = f"wire_copy_in_31_{self.nonce}"
        self.out_table = f"wire_copy_out_31_{self.nonce}"
        self.mysql_health_table = "mysql_health_31"

        self.tiup_bin = resolve_tiup_binary()
        self.tikv_version = resolve_tikv_version()
        self.data_dir = tiup_home_dir() / "data" / self.tag
        assert not self.data_dir.exists(), f"isolated TiUP data dir already exists: {self.data_dir}"
        assert is_owned_data_dir(self.data_dir, self.tag), self.data_dir

        self.reference_dsn = os.environ.get("PG18_REFERENCE_DSN", "")
        self._redactions = (self.reference_dsn,) if self.reference_dsn else ()

        self.pq = LibpqCopyClient()
        self._connections: list[tuple[str, Any]] = []
        self._closed_conns: set[int] = set()
        self._workers: list[RealTiKVWorker] = []
        self._playground_proc: subprocess.Popen[Any] | None = None
        self._playground_log: Any = None
        self._playground_ports: list[int] = []
        self._pd_port: int = 0
        self._playground_meta: dict[str, Any] = {}
        self._scenarios: list[dict[str, Any]] = []
        self._observations_path = self.evidence_dir / "observations.jsonl"
        self._observations_file = self._observations_path.open("w", encoding="utf-8")
        self._versions: dict[str, Any] = {
            "git_head": git_head_sha(),
            "libpq_version": self.pq.lib_version,
            "libpq_library": self.pq.library_path,
            "cargo_target_dir": os.environ.get("CARGO_TARGET_DIR", ""),
            "tiup_bin": self.tiup_bin,
            "requested_tikv_version": self.tikv_version or "default",
            "exact_18_6_verified": False,
        }
        self._unverified_items: list[str] = []
        self._worker_resources: dict[str, Any] = {}
        self._cluster_id: int = 0
        self._restarts_verified: int = 0
        self._prepared_counter: int = 0

    def record_observation(self, event: dict[str, Any]) -> None:
        clean = _sanitize_value(event, self._redactions)
        self._observations_file.write(json.dumps(clean, ensure_ascii=False) + "\n")
        self._observations_file.flush()

    def record_scenario(self, scenario_id: str, details: dict[str, Any]) -> None:
        entry = {"id": scenario_id, **details}
        self._scenarios.append(entry)
        self.record_observation({"kind": "scenario", **entry})
        print(f"PG_COPY_31_SCENARIO_OK {scenario_id}", flush=True)

    def next_stmt_name(self, prefix: str) -> str:
        self._prepared_counter += 1
        return f"cp31_{prefix}_{self._prepared_counter}"

    def start_playground(self, timeout: float = 180.0) -> str:
        offset, ports = reserve_playground_offset()
        self._playground_ports = ports
        self._pd_port = ports[0]
        kv_status_port = ports[3]
        pd_addr = f"127.0.0.1:{self._pd_port}"

        tikv_toml_path = (self.evidence_dir / "tikv.toml").resolve()
        tikv_toml_path.write_text(build_tikv_config_toml(kv_status_port), encoding="utf-8")

        cmd = [self.tiup_bin, "playground"]
        if self.tikv_version:
            cmd.append(self.tikv_version)
        cmd.extend(
            [
                "--mode",
                "tikv-slim",
                "--tag",
                self.tag,
                "--host",
                "127.0.0.1",
                "--port-offset",
                str(offset),
                "--without-monitor",
                "--kv.config",
                str(tikv_toml_path),
            ]
        )

        log_path = self.evidence_dir / "playground.log"
        self._playground_log = log_path.open("w", encoding="utf-8")
        self._playground_proc = subprocess.Popen(
            cmd,
            stdout=self._playground_log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self._playground_meta = {
            "command": cmd,
            "pid": self._playground_proc.pid,
            "tag": self.tag,
            "offset": offset,
            "pd_addr": pd_addr,
            "ports": ports,
            "data_dir": str(self.data_dir),
            "tikv_config": str(tikv_toml_path),
            "log_file": str(log_path),
        }
        (self.evidence_dir / "playground.json").write_text(
            json.dumps(self._playground_meta, indent=2), encoding="utf-8"
        )
        self.record_observation({"kind": "playground_start", **self._playground_meta})

        deadline = time.monotonic() + timeout
        last_err = ""
        while time.monotonic() < deadline:
            if self._playground_proc.poll() is not None:
                self._playground_log.flush()
                log_tail = log_path.read_text(encoding="utf-8", errors="replace")[-4000:]
                raise RuntimeError(
                    f"TiUP playground exited early ({self._playground_proc.returncode}):\n{log_tail}"
                )
            try:
                health = http_get_json(self._pd_port, "/pd/api/v1/health")
                if isinstance(health, list) and health and all(m.get("health") for m in health):
                    stores_doc = http_get_json(self._pd_port, "/pd/api/v1/stores")
                    stores = stores_doc.get("stores") or []
                    if stores and all(
                        s.get("store", {}).get("state_name") == "Up" for s in stores
                    ):
                        pd_ver = http_get_json(self._pd_port, "/pd/api/v1/version")
                        tikv_versions = [
                            s.get("store", {}).get("version", "unknown") for s in stores
                        ]
                        self._versions["pd_version"] = pd_ver
                        self._versions["tikv_versions"] = tikv_versions
                        self._versions["tikv_store_count"] = len(stores)
                        self.record_observation(
                            {
                                "kind": "playground_ready",
                                "pd_addr": pd_addr,
                                "pd_version": pd_ver,
                                "tikv_versions": tikv_versions,
                            }
                        )
                        return pd_addr
            except Exception as exc:
                last_err = repr(exc)
            time.sleep(1.0)

        self._playground_log.flush()
        log_tail = log_path.read_text(encoding="utf-8", errors="replace")[-4000:]
        raise RuntimeError(
            f"TiUP playground readiness timeout after {timeout}s (last_err={last_err}):\n{log_tail}"
        )

    def spawn_worker(self, pd_addr: str, generation: int) -> RealTiKVWorker:
        excluded = set(self._playground_ports)
        for prev in self._workers:
            excluded.update((prev.pg_port, prev.mysql_port, prev.status_port))
        worker = RealTiKVWorker(
            test_binary=self.test_binary,
            pd_addr=pd_addr,
            generation=generation,
            evidence_dir=self.evidence_dir,
            excluded_ports=excluded,
        )
        self._workers.append(worker)
        info = worker.start()
        cid = int(info["cluster_id"])
        if self._cluster_id == 0:
            self._cluster_id = cid
        else:
            assert cid == self._cluster_id, (
                f"cluster_id mismatch across restart: gen{generation}={cid}, prior={self._cluster_id}"
            )
        self.record_observation({"kind": "worker_ready", "generation": generation, **info})
        return worker

    def open_pg_conn(
        self,
        pg_port: int,
        proto_label: str,
        expected_full_proto: int,
        label: str,
    ) -> Any:
        keywords = [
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
        ]
        values = [
            "127.0.0.1",
            str(pg_port),
            "root",
            self.database,
            "disable",
            "disable",
            "15",
            "UTF8",
            proto_label,
            proto_label,
        ]
        conn = self.pq.connect_params(keywords, values, expand_dbname=0)
        assert conn, f"{label}: PQconnectdbParams returned NULL"
        if self.pq.status(conn) != CONNECTION_OK:
            msg = _sanitize_value(self.pq.error_message(conn), self._redactions)
            self.pq.finish(conn)
            raise AssertionError(f"{label} ({proto_label}) connect failed: {msg}")
        self._connections.append((label, conn))
        actual_proto = self.pq.full_protocol_version(conn)
        assert actual_proto == expected_full_proto, (
            label,
            proto_label,
            actual_proto,
            expected_full_proto,
        )
        if "native_server_version" not in self._versions:
            self._versions["native_server_version"] = self.pq.parameter_status(
                conn, "server_version"
            )
            self._versions["native_server_version_num"] = self.pq.server_version(conn)
        for set_sql in (
            "SET client_encoding = 'UTF8'",
            "SET TimeZone = 'UTC'",
            "SET DateStyle = 'ISO, MDY'",
        ):
            res = self.pq.exec_simple(conn, set_sql)
            assert res["status"] == PGRES_COMMAND_OK, (label, set_sql, res)
        assert self.pq.parameter_status(conn, "client_encoding") == "UTF8", label
        assert self.pq.parameter_status(conn, "TimeZone") == "UTC", label
        assert self.pq.parameter_status(conn, "DateStyle") == "ISO, MDY", label
        return conn

    def open_ref_conn(self, proto_label: str = "3.2", expected_full_proto: int = 30002) -> Any:
        assert self.reference_dsn, "PG18_REFERENCE_DSN not set"
        conn = self.pq.connect_params(
            ["dbname", "client_encoding", "min_protocol_version", "max_protocol_version"],
            [self.reference_dsn, "UTF8", proto_label, proto_label],
            expand_dbname=1,
        )
        assert conn, "reference PQconnectdbParams returned NULL"
        if self.pq.status(conn) != CONNECTION_OK:
            msg = _sanitize_value(self.pq.error_message(conn), self._redactions)
            self.pq.finish(conn)
            raise AssertionError(f"PG18 reference connect failed: {msg}")
        self._connections.append(("reference", conn))
        assert self.pq.full_protocol_version(conn) == expected_full_proto
        ver_num = self.pq.server_version(conn)
        assert 180000 <= ver_num < 190000, f"PostgreSQL 18 reference required, got {ver_num}"
        self._versions["reference_server_version"] = self.pq.parameter_status(
            conn, "server_version"
        )
        self._versions["reference_server_version_num"] = ver_num
        self._versions["reference_is_18_4"] = ver_num == 180004
        self._versions["reference_is_18_6"] = ver_num == 180006
        self._versions["exact_18_6_verified"] = ver_num == 180006
        if ver_num != 180006:
            self._unverified_items.append(
                f"exact_pg18_6_reference (observed reference server_version_num={ver_num})"
            )
        return conn

    def close_conn(self, conn: Any) -> None:
        if conn and id(conn) not in self._closed_conns:
            self._closed_conns.add(id(conn))
            try:
                if self.pq.status(conn) == CONNECTION_OK:
                    tx = self.pq.transaction_status(conn)
                    if tx in (PQTRANS_INTRANS, PQTRANS_INERROR):
                        self.pq.exec_simple(conn, "ROLLBACK")
            finally:
                self.pq.finish(conn)

    def exec_ok(self, conn: Any, sql: str, expected_status: int | None = None) -> dict[str, Any]:
        res = self.pq.exec_simple(conn, sql)
        if expected_status is not None:
            assert res["status"] == expected_status, (sql, expected_status, res)
        else:
            assert res["status"] in (PGRES_COMMAND_OK, PGRES_TUPLES_OK), (sql, res)
        return res

    def pg_select_in(self, conn: Any) -> dict[str, Any]:
        return self.exec_ok(
            conn,
            f"SELECT id, v, n FROM public.{self.in_table} ORDER BY id",
            PGRES_TUPLES_OK,
        )

    def pg_select_out(self, conn: Any) -> dict[str, Any]:
        return self.exec_ok(
            conn,
            f"SELECT id, v FROM public.{self.out_table} ORDER BY id",
            PGRES_TUPLES_OK,
        )

    def mysql_select_in(self, worker: RealTiKVWorker) -> list[list[str | None]]:
        return worker.mysql_query(
            f"SELECT id, v, n FROM {self.database}.{self.in_table} ORDER BY id"
        )

    def mysql_select_out(self, worker: RealTiKVWorker) -> list[list[str | None]]:
        return worker.mysql_query(
            f"SELECT id, v FROM {self.database}.{self.out_table} ORDER BY id"
        )

    def assert_dual_in_rows(
        self,
        worker: RealTiKVWorker,
        pg_conns: list[tuple[str, Any]],
        expected: list[list[str | None]],
        label: str,
    ) -> None:
        for cname, conn in pg_conns:
            res = self.pg_select_in(conn)
            assert res["rows_text"] == expected, (label, cname, res["rows_text"], expected)
            oids = [f["oid"] for f in res["fields"]]
            assert oids == [23, 25, 23], (label, cname, oids)
        mysql_rows = self.mysql_select_in(worker)
        assert mysql_rows == expected, (label, "mysql", mysql_rows, expected)

    def assert_dual_out_rows(
        self,
        worker: RealTiKVWorker,
        pg_conns: list[tuple[str, Any]],
        expected: list[list[str | None]],
        label: str,
    ) -> None:
        for cname, conn in pg_conns:
            res = self.pg_select_out(conn)
            assert res["rows_text"] == expected, (label, cname, res["rows_text"], expected)
            oids = [f["oid"] for f in res["fields"]]
            assert oids == [23, 25], (label, cname, oids)
        mysql_rows = self.mysql_select_out(worker)
        assert mysql_rows == expected, (label, "mysql", mysql_rows, expected)

    def assert_mysql_health(self, worker: RealTiKVWorker, label: str) -> None:
        rows = worker.mysql_query(
            f"SELECT id FROM {self.database}.{self.mysql_health_table} ORDER BY id"
        )
        assert rows == [["31"]], (label, "mysql_health", rows)

    def assert_copy_out_three_formats(
        self,
        conn_simple: Any,
        conn_ext: Any,
        expected_in: list[list[str | None]],
        expected_out: list[list[str | None]],
        label: str,
    ) -> dict[str, int]:
        """Verify COPY OUT in text, CSV (with HEADER), and binary across Simple & Extended."""
        in_query = f"SELECT id, v, n FROM public.{self.in_table} ORDER BY id"
        out_query = f"SELECT id, v FROM public.{self.out_table} ORDER BY id"
        n_in = len(expected_in)
        n_out = len(expected_out)
        text_h3 = {"binary": 0, "nfields": 3, "formats": [0, 0, 0]}
        bin_h3 = {"binary": 1, "nfields": 3, "formats": [1, 1, 1]}
        text_h2 = {"binary": 0, "nfields": 2, "formats": [0, 0]}
        bin_h2 = {"binary": 1, "nfields": 2, "formats": [1, 1]}

        # 1. Text COPY OUT (Simple 3.0 + Extended params 3.2)
        t_in = self.pq.run_copy_out(
            conn_simple, f"COPY ({in_query}) TO STDOUT WITH (FORMAT text)", mode="simple"
        )
        assert t_in["phase"] == "post_H" and t_in["h_header"] == text_h3, (label, t_in)
        assert t_in["eof_rc"] == -1 and t_in["final"]["status"] == PGRES_COMMAND_OK, (label, t_in)
        assert t_in["final"]["command"] == f"COPY {n_in}", (label, t_in["final"])
        assert t_in["tx_status"] == PQTRANS_IDLE
        assert parse_pgcopy_text_rows(t_in["payload"]) == expected_in, (label, "text_in")

        t_out = self.pq.run_copy_out(
            conn_ext, f"COPY public.{self.out_table} TO STDOUT WITH (FORMAT text)", mode="params"
        )
        assert t_out["phase"] == "post_H" and t_out["h_header"] == text_h2, (label, t_out)
        assert t_out["final"]["command"] == f"COPY {n_out}", (label, t_out["final"])
        assert sorted(parse_pgcopy_text_rows(t_out["payload"]), key=lambda r: int(r[0] or "0")) == (
            expected_out
        ), (label, "text_out")

        # 2. CSV COPY OUT with HEADER (Extended params 3.2 + reordered column subset Simple 3.0)
        c_in = self.pq.run_copy_out(
            conn_ext,
            f"COPY ({in_query}) TO STDOUT WITH (FORMAT csv, HEADER true)",
            mode="params",
        )
        assert c_in["phase"] == "post_H" and c_in["h_header"] == text_h3, (label, c_in)
        assert c_in["final"]["command"] == f"COPY {n_in}", (label, c_in["final"])
        assert c_in["tx_status"] == PQTRANS_IDLE
        c_hdr, c_rows = parse_pgcopy_csv_rows(c_in["payload"], has_header=True)
        assert c_hdr == ["id", "v", "n"], (label, c_hdr)
        assert c_rows == expected_in, (label, "csv_in", c_rows, expected_in)

        c_sub = self.pq.run_copy_out(
            conn_simple,
            f"COPY public.{self.out_table} (v, id) TO STDOUT WITH (FORMAT csv, HEADER true)",
            mode="simple",
        )
        assert c_sub["phase"] == "post_H" and c_sub["h_header"] == text_h2, (label, c_sub)
        assert c_sub["final"]["command"] == f"COPY {n_out}", (label, c_sub["final"])
        sub_hdr, sub_rows = parse_pgcopy_csv_rows(c_sub["payload"], has_header=True)
        assert sub_hdr == ["v", "id"], (label, sub_hdr)
        reordered_expected = [[r[1], r[0]] for r in expected_out]
        assert sorted(sub_rows, key=lambda r: int(r[1] or "0")) == reordered_expected, (
            label,
            "csv_sub",
        )

        # 3. Binary COPY OUT (Extended prepared 3.2 + Simple 3.0)
        b_in = self.pq.run_copy_out(
            conn_ext,
            f"COPY ({in_query}) TO STDOUT WITH (FORMAT binary)",
            mode="prepared",
            stmt_name=self.next_stmt_name("bout"),
        )
        assert b_in["phase"] == "post_H" and b_in["h_header"] == bin_h3, (label, b_in)
        assert b_in["eof_rc"] == -1 and b_in["final"]["status"] == PGRES_COMMAND_OK, (label, b_in)
        assert b_in["final"]["command"] == f"COPY {n_in}", (label, b_in["final"])
        assert b_in["tx_status"] == PQTRANS_IDLE
        assert parse_pgcopy_binary(b_in["payload"], ["int4", "text", "int4"]) == expected_in, (
            label,
            "bin_in",
        )

        b_out = self.pq.run_copy_out(
            conn_simple, f"COPY ({out_query}) TO STDOUT WITH (FORMAT binary)", mode="simple"
        )
        assert b_out["phase"] == "post_H" and b_out["h_header"] == bin_h2, (label, b_out)
        assert b_out["final"]["command"] == f"COPY {n_out}", (label, b_out["final"])
        assert parse_pgcopy_binary(b_out["payload"], ["int4", "text"]) == expected_out, (
            label,
            "bin_out",
        )

        return {
            "text_in_bytes": len(t_in["payload"]),
            "csv_in_bytes": len(c_in["payload"]),
            "binary_in_bytes": len(b_in["payload"]),
            "binary_out_bytes": len(b_out["payload"]),
        }

    def assert_worker_idle_resources(
        self, worker: RealTiKVWorker, key: str, require_admitted: bool = True
    ) -> dict[str, Any]:
        res = worker.resources()
        pg_res = res["pg_resources"]
        copy_in = res["copy_in"]
        copy_out = res["copy_out"]
        guards = res["open_guards"]

        assert pg_res[0] == 0 and pg_res[1] == 0, (key, "pg active/socket leak", res)
        assert copy_in["active_sessions"] == 0, (key, copy_in)
        assert copy_in["active_staged_bytes"] == 0, (key, copy_in)
        assert copy_in["active_staged_rows"] == 0, (key, copy_in)
        assert copy_in["active_input_bytes"] == 0, (key, copy_in)
        assert copy_out["active_sessions"] == 0, (key, copy_out)
        assert copy_out["active_buffered_bytes"] == 0, (key, copy_out)
        assert copy_out["active_in_flight_bytes"] == 0, (key, copy_out)
        assert copy_out["active_output_bytes"] == 0, (key, copy_out)
        assert copy_out["active_rows_emitted"] == 0, (key, copy_out)
        assert guards["copy_in"] == 0, (key, guards)
        assert guards["copy_out_table"] == 0, (key, guards)
        assert guards["copy_out_query"] == 0, (key, guards)
        if require_admitted:
            assert copy_in["admitted_total"] > 0, (key, copy_in)
            assert copy_out["admitted_total"] > 0, (key, copy_out)

        res["after_idle_ok"] = True
        self._worker_resources[key] = res
        return res

    def run_optional_reference_check(
        self,
        expected_rows: list[list[str | None]],
        target_conn: Any,
    ) -> dict[str, Any]:
        """If PG18_REFERENCE_DSN is set, verify reference version & byte-level COPY parity."""
        if not self.reference_dsn:
            self._unverified_items.append("reference_pg18_diagnostics (PG18_REFERENCE_DSN not set)")
            return {"status": "unverified", "reason": "PG18_REFERENCE_DSN not set"}

        ref_conn = self.open_ref_conn("3.2", 30002)
        ref_tbl = f"pg_copy_31_ref_{self.nonce}"
        try:
            self.exec_ok(ref_conn, f"DROP TABLE IF EXISTS public.{ref_tbl}", PGRES_COMMAND_OK)
            self.exec_ok(
                ref_conn,
                f"CREATE TABLE public.{ref_tbl} (id integer PRIMARY KEY, v text, n integer NOT NULL DEFAULT 7 CHECK (n > 0))",
                PGRES_COMMAND_OK,
            )
            # Load identical rows into PG18 reference via binary COPY IN.
            bin_rows = [
                [("int4", int(r[0] or "0")), ("text", r[1]), ("int4", int(r[2] or "0"))]
                for r in expected_rows
            ]
            ref_in = self.pq.run_copy_in(
                ref_conn,
                f"COPY public.{ref_tbl} (id, v, n) FROM STDIN WITH (FORMAT binary)",
                [build_pgcopy_binary(bin_rows)],
                mode="simple",
            )
            assert ref_in["final"]["status"] == PGRES_COMMAND_OK, ref_in
            assert ref_in["final"]["command"] == f"COPY {len(expected_rows)}", ref_in

            # Compare 3-format COPY OUT payloads byte-for-byte with RealTiKV AsterSQL.
            matched_formats: list[str] = []
            for fmt, opt in (
                ("text", "FORMAT text"),
                ("csv_header", "FORMAT csv, HEADER true"),
                ("binary", "FORMAT binary"),
            ):
                nat_o = self.pq.run_copy_out(
                    target_conn,
                    f"COPY (SELECT id, v, n FROM public.{self.in_table} ORDER BY id) TO STDOUT WITH ({opt})",
                    mode="simple",
                )
                ref_o = self.pq.run_copy_out(
                    ref_conn,
                    f"COPY (SELECT id, v, n FROM public.{ref_tbl} ORDER BY id) TO STDOUT WITH ({opt})",
                    mode="simple",
                )
                assert nat_o["payload"] == ref_o["payload"], (
                    f"RealTiKV vs PG18 reference COPY OUT mismatch ({fmt})"
                )
                assert nat_o["final"]["command"] == ref_o["final"]["command"], (fmt, nat_o, ref_o)
                matched_formats.append(fmt)

            # Spot-check error SQLSTATE parity against PG18 reference.
            ref_bad_int = self.pq.run_copy_in(
                ref_conn,
                f"COPY public.{ref_tbl} (id, v, n) FROM STDIN WITH (FORMAT text)",
                [b"bad_int\tx\t1\n"],
                mode="simple",
            )
            assert ref_bad_int["final"]["errors"]["C"] == "22P02", ref_bad_int
            ref_dup = self.pq.run_copy_in(
                ref_conn,
                f"COPY public.{ref_tbl} (id, v, n) FROM STDIN WITH (FORMAT text)",
                [b"90\tdup\t1\n"],
                mode="simple",
            )
            assert ref_dup["final"]["errors"]["C"] == "23505", ref_dup
            return {
                "status": "verified",
                "matched_formats": matched_formats,
                "reference_server_version_num": self._versions["reference_server_version_num"],
                "exact_18_6_verified": self._versions["exact_18_6_verified"],
            }
        finally:
            try:
                self.pq.exec_simple(ref_conn, f"DROP TABLE IF EXISTS public.{ref_tbl}")
            except Exception:
                pass
            self.close_conn(ref_conn)

    def run_suite(self) -> None:
        pd_addr = self.start_playground()

        # ====================================================================
        # Generation 1: RealTiKV writes, commits, rollbacks, disconnect/reconnect,
        #               and 3-format COPY OUT.
        # ====================================================================
        gen1 = self.spawn_worker(pd_addr, generation=1)
        gen1.mysql_query(f"CREATE DATABASE {self.database}")
        gen1.mysql_query(f"CREATE TABLE {self.database}.{self.mysql_health_table} (id INT)")
        gen1.mysql_query(f"INSERT INTO {self.database}.{self.mysql_health_table} VALUES (31)")
        self.assert_mysql_health(gen1, "gen1/init")

        a = self.open_pg_conn(gen1.pg_port, "3.0", 30000, "gen1_A_3.0")
        b = self.open_pg_conn(gen1.pg_port, "3.2", 30002, "gen1_B_3.2")

        # Scenario 1: Baseline S0 fixture + dual-protocol readback.
        for sql in (
            f"CREATE TABLE public.{self.in_table} ("
            "id integer PRIMARY KEY, "
            "v text, "
            "n integer NOT NULL DEFAULT 7 CHECK (n > 0)"
            ")",
            f"INSERT INTO public.{self.in_table} VALUES (90, 'base', 7)",
            f"CREATE TABLE public.{self.out_table} (id integer PRIMARY KEY, v text)",
        ):
            self.exec_ok(a, sql, PGRES_COMMAND_OK)
        for row_id, row_v in S0_OUT_ROWS:
            ins = self.pq.exec_params_text(
                a,
                f"INSERT INTO public.{self.out_table} VALUES ($1, $2)",
                [23, 25],
                [row_id, row_v],
            )
            assert ins["status"] == PGRES_COMMAND_OK, ins

        expected_in: list[list[str | None]] = list(S0_IN_ROWS)
        self.assert_dual_in_rows(gen1, [("A", a), ("B", b)], expected_in, "s1/baseline_in")
        self.assert_dual_out_rows(gen1, [("A", a), ("B", b)], S0_OUT_ROWS, "s1/baseline_out")
        self.record_scenario(
            "realtikv/baseline_setup_and_dual_readback",
            {"cluster_id": self._cluster_id, "s0_in_rows": len(expected_in), "s0_out_rows": len(S0_OUT_ROWS)},
        )

        # Scenario 2: Text COPY IN commit (chunked UTF-8/escapes/NULL/empty + DEFAULT) & dual read.
        sql_in_text = f"COPY public.{self.in_table} (id, v, n) FROM STDIN WITH (FORMAT text)"
        text_payload = (
            b"1\t\\N\t10\n"
            b"2\t\t20\n"
            b"3\t\xc3\xa9\t30\n"
            b"4\ta\\tb,c\"d\\\\e\\rf\\ng\t40\n"
            b"5\t\\\\N\t50\n"
        )
        t_res = self.pq.run_copy_in(
            a, sql_in_text, split_chunks(text_payload, [1, 0, 2, 5, 3]), mode="simple"
        )
        assert t_res["phase"] == "post_G", t_res
        assert t_res["g_header"] == {"binary": 0, "nfields": 3, "formats": [0, 0, 0]}, t_res
        assert t_res["final"]["status"] == PGRES_COMMAND_OK, t_res
        assert t_res["final"]["command"] == "COPY 5" and t_res["final"]["cmd_tuples"] == "5", t_res
        assert t_res["tx_status"] == PQTRANS_IDLE

        t_def = self.pq.run_copy_in(
            a,
            f"COPY public.{self.in_table} (id, v) FROM STDIN WITH (FORMAT text)",
            [b"6\tdefault_text\n"],
            mode="simple",
        )
        assert t_def["g_header"] == {"binary": 0, "nfields": 2, "formats": [0, 0]}, t_def
        assert t_def["final"]["command"] == "COPY 1", t_def

        expected_in = sorted(
            expected_in
            + [
                ["1", None, "10"],
                ["2", "", "20"],
                ["3", "é", "30"],
                ["4", 'a\tb,c"d\\e\rf\ng', "40"],
                ["5", "\\N", "50"],
                ["6", "default_text", "7"],
            ],
            key=lambda r: int(r[0] or "0"),
        )
        self.assert_dual_in_rows(gen1, [("A", a), ("B", b)], expected_in, "s2/after_text")
        self.record_scenario(
            "realtikv/copy_in_text_commit_and_dual_read",
            {"protocol": "3.0", "mode": "simple", "rows_after": len(expected_in)},
        )

        # Scenario 3: CSV COPY IN commit (Extended params 3.2, HEADER true, multiline/quotes/NULL) & dual read.
        csv_payload = (
            b"id,v,n\n"
            b"11,,110\n"
            b'12,"",120\n'
            b'13,"a,b""c\nd",130\n'
            b"14,\xc3\xa9_csv,140\n"
        )
        c_res = self.pq.run_copy_in(
            b,
            f"COPY public.{self.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv, HEADER true)",
            split_chunks(csv_payload, [2, 1, 0, 4, 3]),
            mode="params",
        )
        assert c_res["phase"] == "post_G", c_res
        assert c_res["g_header"] == {"binary": 0, "nfields": 3, "formats": [0, 0, 0]}, c_res
        assert c_res["final"]["status"] == PGRES_COMMAND_OK, c_res
        assert c_res["final"]["command"] == "COPY 4" and c_res["final"]["cmd_tuples"] == "4", c_res
        assert c_res["tx_status"] == PQTRANS_IDLE

        expected_in = sorted(
            expected_in
            + [
                ["11", None, "110"],
                ["12", "", "120"],
                ["13", 'a,b"c\nd', "130"],
                ["14", "é_csv", "140"],
            ],
            key=lambda r: int(r[0] or "0"),
        )
        self.assert_dual_in_rows(gen1, [("A", a), ("B", b)], expected_in, "s3/after_csv")
        self.record_scenario(
            "realtikv/copy_in_csv_commit_and_dual_read",
            {"protocol": "3.2", "mode": "params", "rows_after": len(expected_in)},
        )

        # Scenario 4: Binary COPY IN commit (Extended prepared 3.2, chunked PGCOPY stream) & dual read.
        sql_in_bin = f"COPY public.{self.in_table} (id, v, n) FROM STDIN WITH (FORMAT binary)"
        bin_payload = build_pgcopy_binary(
            [
                [("int4", 21), ("text", None), ("int4", 210)],
                [("int4", 22), ("text", ""), ("int4", 220)],
                [("int4", 23), ("text", "é_bin"), ("int4", 230)],
            ]
        )
        b_res = self.pq.run_copy_in(
            b,
            sql_in_bin,
            split_chunks(bin_payload, [3, 1, 0, 5, 2, 7]),
            mode="prepared",
            stmt_name=self.next_stmt_name("bin_in"),
        )
        assert b_res["phase"] == "post_G", b_res
        assert b_res["g_header"] == {"binary": 1, "nfields": 3, "formats": [1, 1, 1]}, b_res
        assert b_res["final"]["status"] == PGRES_COMMAND_OK, b_res
        assert b_res["final"]["command"] == "COPY 3" and b_res["final"]["cmd_tuples"] == "3", b_res
        assert b_res["tx_status"] == PQTRANS_IDLE

        expected_in = sorted(
            expected_in
            + [
                ["21", None, "210"],
                ["22", "", "220"],
                ["23", "é_bin", "230"],
            ],
            key=lambda r: int(r[0] or "0"),
        )
        self.assert_dual_in_rows(gen1, [("A", a), ("B", b)], expected_in, "s4/after_binary")
        self.record_scenario(
            "realtikv/copy_in_binary_commit_and_dual_read",
            {"protocol": "3.2", "mode": "prepared", "rows_after": len(expected_in)},
        )

        # Scenario 5: Explicit transaction ROLLBACK (3.0 Simple) and COMMIT (3.2 Extended) isolation.
        self.exec_ok(a, "BEGIN", PGRES_COMMAND_OK)
        tx_rb = self.pq.run_copy_in(
            a, sql_in_text, [b"31\ttx_rb_1\t310\n32\t\\N\t320\n"], mode="simple"
        )
        assert tx_rb["final"]["status"] == PGRES_COMMAND_OK and tx_rb["final"]["command"] == "COPY 2"
        assert tx_rb["tx_status"] == PQTRANS_INTRANS
        a_in_tx = self.pg_select_in(a)["rows_text"]
        assert any(r[0] == "31" for r in a_in_tx) and any(r[0] == "32" for r in a_in_tx)
        # B (fresh snapshot) and MySQL must NOT see uncommitted rows.
        self.assert_dual_in_rows(gen1, [("B", b)], expected_in, "s5/uncommitted_hidden_rb")
        self.exec_ok(a, "ROLLBACK", PGRES_COMMAND_OK)
        assert self.pq.transaction_status(a) == PQTRANS_IDLE
        self.assert_dual_in_rows(gen1, [("A", a), ("B", b)], expected_in, "s5/after_rollback")

        self.exec_ok(b, "BEGIN", PGRES_COMMAND_OK)
        tx_cm_payload = build_pgcopy_binary(
            [
                [("int4", 33), ("text", "tx_cm_bin"), ("int4", 330)],
                [("int4", 34), ("text", None), ("int4", 340)],
            ]
        )
        tx_cm = self.pq.run_copy_in(b, sql_in_bin, [tx_cm_payload], mode="params")
        assert tx_cm["final"]["status"] == PGRES_COMMAND_OK and tx_cm["final"]["command"] == "COPY 2"
        assert tx_cm["tx_status"] == PQTRANS_INTRANS
        self.assert_dual_in_rows(gen1, [("A", a)], expected_in, "s5/uncommitted_hidden_cm")
        self.exec_ok(b, "COMMIT", PGRES_COMMAND_OK)
        assert self.pq.transaction_status(b) == PQTRANS_IDLE
        expected_in = sorted(
            expected_in + [["33", "tx_cm_bin", "330"], ["34", None, "340"]],
            key=lambda r: int(r[0] or "0"),
        )
        self.assert_dual_in_rows(gen1, [("A", a), ("B", b)], expected_in, "s5/after_commit")
        self.record_scenario(
            "realtikv/copy_in_explicit_tx_commit_and_rollback",
            {"rollback_isolated": True, "commit_visible_dual": True, "rows_after": len(expected_in)},
        )

        # Scenario 6: Atomic failure rollback across all 3 formats (zero partial commit!).
        valid_bin_prefix = (
            struct.pack("!h", 3)
            + struct.pack("!ii", 4, 83)
            + struct.pack("!i", 16)
            + b"must_not_persist"
            + struct.pack("!ii", 4, 83)
        )
        bad_bin_colcount = (
            PGCOPY_HEADER
            + valid_bin_prefix
            + struct.pack("!h", 2)
            + struct.pack("!ii", 4, 84)
            + struct.pack("!i", 1)
            + b"x"
            + PGCOPY_TRAILER
        )
        bad_bin_intlen = (
            PGCOPY_HEADER
            + valid_bin_prefix
            + struct.pack("!h", 3)
            + struct.pack("!i", 2)
            + b"\x00\x01"
            + struct.pack("!i", 1)
            + b"x"
            + struct.pack("!ii", 4, 84)
            + PGCOPY_TRAILER
        )
        sql_in_csv = f"COPY public.{self.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv)"

        failure_cases: list[tuple[str, Any, str, str, list[bytes], str | None, str, bool]] = [
            ("text_bad_int_auto", a, "simple", sql_in_text, [b"81\tno_persist\t81\nbad_int\tx\t1\n"], None, "22P02", False),
            ("text_bad_int_tx", a, "simple", sql_in_text, [b"81\tno_persist\t81\nbad_int\tx\t1\n"], None, "22P02", True),
            ("text_dup_pk", b, "params", sql_in_text, [b"81\tno_persist\t81\n90\tdup\t1\n"], None, "23505", False),
            ("text_check_fail", a, "simple", sql_in_text, [b"81\tno_persist\t81\n85\tbad_chk\t-1\n"], None, "23514", False),
            ("text_copyfail_auto", a, "simple", sql_in_text, [b"81\tno_persist\t81\n"], "realtikv copyfail auto", "57014", False),
            ("text_copyfail_tx", b, "params", sql_in_text, [b"81\tno_persist\t81\n"], "realtikv copyfail tx", "57014", True),
            ("csv_unclosed_quote", a, "simple", sql_in_csv, [b'82,no_persist_csv,82\n86,"unclosed,1\n'], None, "22P04", False),
            ("csv_not_null", b, "params", sql_in_csv, [b"82,no_persist_csv,82\n86,bad_null,\n"], None, "23502", False),
            ("bin_bad_sig", a, "simple", sql_in_bin, [b"BADSIGNATUR1234567890"], None, "22P04", False),
            ("bin_wrong_colcount", a, "simple", sql_in_bin, [bad_bin_colcount], None, "22P04", False),
            ("bin_bad_intlen", b, "params", sql_in_bin, [bad_bin_intlen], None, "22P03", False),
        ]
        observed_error_states: dict[str, str] = {}
        for flabel, conn, mode, fsql, chunks, errmsg, exp_state, in_tx in failure_cases:
            if in_tx:
                self.exec_ok(conn, "BEGIN", PGRES_COMMAND_OK)
            fres = self.pq.run_copy_in(conn, fsql, chunks, errormsg=errmsg, mode=mode)
            assert fres["phase"] == "post_G", (flabel, fres)
            assert fres["final"]["status"] == PGRES_FATAL_ERROR, (flabel, fres)
            assert fres["final"]["command"] == "", (flabel, fres["final"])
            actual_state = fres["final"]["errors"]["C"]
            assert actual_state == exp_state, (flabel, actual_state, exp_state, fres["final"])
            exp_tx = PQTRANS_INERROR if in_tx else PQTRANS_IDLE
            assert fres["tx_status"] == exp_tx, (flabel, fres["tx_status"], exp_tx)
            observed_error_states[flabel] = actual_state
            if in_tx:
                aborted = self.pq.exec_simple(conn, "SELECT 1")
                assert aborted["status"] == PGRES_FATAL_ERROR, (flabel, aborted)
                assert aborted["errors"]["C"] == "25P02", (flabel, aborted)
                self.exec_ok(conn, "ROLLBACK", PGRES_COMMAND_OK)
                assert self.pq.transaction_status(conn) == PQTRANS_IDLE
            assert self.exec_ok(conn, "SELECT 1::int4", PGRES_TUPLES_OK)["rows_text"] == [["1"]]
            self.assert_dual_in_rows(gen1, [("A", a), ("B", b)], expected_in, f"s6/{flabel}")

        # Recovery write after failures must succeed cleanly.
        rec_res = self.pq.run_copy_in(a, sql_in_text, [b"35\tafter_err_ok\t350\n"], mode="simple")
        assert rec_res["final"]["status"] == PGRES_COMMAND_OK and rec_res["final"]["command"] == "COPY 1"
        expected_in = sorted(expected_in + [["35", "after_err_ok", "350"]], key=lambda r: int(r[0] or "0"))
        self.assert_dual_in_rows(gen1, [("A", a), ("B", b)], expected_in, "s6/after_recovery_copy")
        self.record_scenario(
            "realtikv/copy_in_failure_rollbacks_all_three_formats",
            {"error_sqlstates": observed_error_states, "rows_after": len(expected_in)},
        )

        # Scenario 7: Disconnect all PG clients and reconnect fresh A2 (3.0) & B2 (3.2) + MySQL.
        self.close_conn(a)
        self.close_conn(b)
        a2 = self.open_pg_conn(gen1.pg_port, "3.0", 30000, "gen1_A2_3.0")
        b2 = self.open_pg_conn(gen1.pg_port, "3.2", 30002, "gen1_B2_3.2")
        self.assert_dual_in_rows(gen1, [("A2", a2), ("B2", b2)], expected_in, "s7/reconnect_in")
        self.assert_dual_out_rows(gen1, [("A2", a2), ("B2", b2)], S0_OUT_ROWS, "s7/reconnect_out")
        self.assert_mysql_health(gen1, "s7/reconnect_mysql")
        self.record_scenario(
            "realtikv/disconnect_reconnect_dual_readback",
            {"reconnected_protocols": ["3.0", "3.2"], "verified_rows": len(expected_in)},
        )

        # Scenario 8: COPY OUT all 3 formats (exact values + filtered + zero-row) on reconnected clients.
        out_sizes = self.assert_copy_out_three_formats(a2, b2, expected_in, S0_OUT_ROWS, "s8/gen1")
        # Filtered + zero-row checks
        filt = self.pq.run_copy_out(
            a2,
            f"COPY (SELECT id, v FROM public.{self.out_table} WHERE id >= 2 ORDER BY id) TO STDOUT WITH (FORMAT binary)",
            mode="simple",
        )
        assert filt["final"]["command"] == "COPY 4", filt
        assert parse_pgcopy_binary(filt["payload"], ["int4", "text"]) == S0_OUT_ROWS[1:]

        zero_q = f"SELECT id, v FROM public.{self.out_table} WHERE id < 0"
        for zfmt, zopt, zexp in (
            ("text", "FORMAT text", b""),
            ("csv", "FORMAT csv", b""),
            ("csv_header", "FORMAT csv, HEADER true", b"id,v\n"),
            ("binary", "FORMAT binary", PGCOPY_HEADER + PGCOPY_TRAILER),
        ):
            zr = self.pq.run_copy_out(b2, f"COPY ({zero_q}) TO STDOUT WITH ({zopt})", mode="params")
            assert zr["final"]["command"] == "COPY 0" and zr["payload"] == zexp, (zfmt, zr)

        self.record_scenario(
            "realtikv/copy_out_all_three_formats_exact_values",
            {"byte_sizes": out_sizes, "filtered_and_zero_verified": True},
        )

        # Close Gen 1 clients, verify Gen 1 resources return to idle, and STOP Gen 1 server process.
        self.close_conn(a2)
        self.close_conn(b2)
        self.assert_worker_idle_resources(gen1, "gen1", require_admitted=True)
        gen1_stop = gen1.stop()
        self.record_observation({"kind": "worker_stopped", "generation": 1, **gen1_stop})

        # ====================================================================
        # Generation 2: Brand-new AsterSQL Server OS process against the SAME
        #               RealTiKV PD -> full process-restart durability readback!
        # ====================================================================
        gen2 = self.spawn_worker(pd_addr, generation=2)
        self._restarts_verified += 1
        r1 = self.open_pg_conn(gen2.pg_port, "3.0", 30000, "gen2_R1_3.0")
        r2 = self.open_pg_conn(gen2.pg_port, "3.2", 30002, "gen2_R2_3.2")

        # Scenario 9: Readback after full server restart (ZERO writes on Gen 2 first!).
        self.assert_dual_in_rows(gen2, [("R1", r1), ("R2", r2)], expected_in, "s9/restart_in")
        self.assert_dual_out_rows(gen2, [("R1", r1), ("R2", r2)], S0_OUT_ROWS, "s9/restart_out")
        self.assert_mysql_health(gen2, "s9/restart_mysql")
        restart_out_sizes = self.assert_copy_out_three_formats(
            r1, r2, expected_in, S0_OUT_ROWS, "s9/gen2_restart"
        )
        self.record_scenario(
            "realtikv/full_server_restart_persistence_and_dual_readback",
            {
                "cluster_id": self._cluster_id,
                "persisted_in_rows": len(expected_in),
                "persisted_out_rows": len(S0_OUT_ROWS),
                "copy_out_byte_sizes": restart_out_sizes,
            },
        )

        # Scenario 10: Post-restart COPY IN commit + failure rollback + optional PG18 parity + clean DROP.
        post_bin = build_pgcopy_binary([[("int4", 41), ("text", "post_restart_bin"), ("int4", 410)]])
        post_ok = self.pq.run_copy_in(r2, sql_in_bin, [post_bin], mode="params")
        assert post_ok["final"]["status"] == PGRES_COMMAND_OK and post_ok["final"]["command"] == "COPY 1"
        expected_in = sorted(
            expected_in + [["41", "post_restart_bin", "410"]],
            key=lambda r: int(r[0] or "0"),
        )
        self.assert_dual_in_rows(gen2, [("R1", r1), ("R2", r2)], expected_in, "s10/post_write")

        post_fail = self.pq.run_copy_in(
            r1, sql_in_text, [b"89\tpost_restart_fail\t89\nbad_int\tx\t1\n"], mode="simple"
        )
        assert post_fail["final"]["status"] == PGRES_FATAL_ERROR
        assert post_fail["final"]["errors"]["C"] == "22P02"
        assert post_fail["tx_status"] == PQTRANS_IDLE
        self.assert_dual_in_rows(gen2, [("R1", r1), ("R2", r2)], expected_in, "s10/post_rollback")

        post_out = self.pq.run_copy_out(
            r2,
            f"COPY (SELECT id, v, n FROM public.{self.in_table} ORDER BY id) TO STDOUT WITH (FORMAT binary)",
            mode="params",
        )
        assert post_out["final"]["command"] == f"COPY {len(expected_in)}"
        assert parse_pgcopy_binary(post_out["payload"], ["int4", "text", "int4"]) == expected_in

        ref_check = self.run_optional_reference_check(expected_in, r1)

        # Clean DROP tables outside transaction, close PG connections, DROP database via MySQL.
        self.exec_ok(r1, f"DROP TABLE public.{self.in_table}", PGRES_COMMAND_OK)
        self.exec_ok(r1, f"DROP TABLE public.{self.out_table}", PGRES_COMMAND_OK)
        self.close_conn(r1)
        self.close_conn(r2)
        gen2.mysql_query(f"DROP DATABASE {self.database}")

        self.assert_worker_idle_resources(gen2, "gen2", require_admitted=True)
        gen2_stop = gen2.stop()
        self.record_observation({"kind": "worker_stopped", "generation": 2, **gen2_stop})
        self.record_scenario(
            "realtikv/post_restart_write_rollback_and_cleanup",
            {
                "post_restart_rows": len(expected_in),
                "reference_check": ref_check,
                "database_dropped": True,
            },
        )

    def cleanup_all(self) -> dict[str, Any]:
        """Guaranteed teardown: clients -> workers -> playground -> PD check -> owned data dir."""
        errors: list[str] = []

        # 1. Close any remaining PG connections.
        for label, conn in list(self._connections):
            try:
                self.close_conn(conn)
            except Exception as exc:
                errors.append(f"close_conn({label}): {exc!r}")

        # 2. Stop any still-running worker processes.
        for worker in reversed(self._workers):
            try:
                worker.force_cleanup()
            except Exception as exc:
                errors.append(f"stop_worker(gen{worker.generation}): {exc!r}")

        # 3. Stop TiUP playground (graceful SIGINT first, then SIGTERM/SIGKILL).
        if self._playground_proc is not None:
            try:
                stop_process_group(self._playground_proc, signal.SIGINT, timeout=30.0)
            except Exception as exc:
                errors.append(f"stop_playground: {exc!r}")
        if self._playground_log is not None and not self._playground_log.closed:
            try:
                self._playground_log.close()
            except Exception:
                pass

        # 4. Wait for all owned ports to close and verify PD is unreachable.
        all_ports = list(self._playground_ports)
        for worker in self._workers:
            all_ports.extend((worker.pg_port, worker.mysql_port))
        deadline = time.monotonic() + 20.0
        while any(is_port_listening(p) for p in all_ports) and time.monotonic() < deadline:
            time.sleep(0.2)
        open_ports = [p for p in all_ports if is_port_listening(p)]
        all_ports_closed = len(open_ports) == 0
        pd_unreachable = True if self._pd_port == 0 else is_pd_unreachable(self._pd_port)
        if not all_ports_closed:
            errors.append(f"owned ports still open after teardown: {open_ports}")
        if not pd_unreachable:
            errors.append(f"PD endpoint 127.0.0.1:{self._pd_port} still reachable after teardown")

        # 5. Remove ONLY our owned TiUP tag data directory after processes exited.
        data_removed = not self.data_dir.exists()
        if not data_removed and all_ports_closed and pd_unreachable:
            if is_owned_data_dir(self.data_dir, self.tag):
                try:
                    shutil.rmtree(self.data_dir)
                    data_removed = not self.data_dir.exists()
                except Exception as exc:
                    errors.append(f"rmtree({self.data_dir}): {exc!r}")
            else:
                errors.append(f"refused to delete unowned path: {self.data_dir}")

        cleanup_doc = {
            "tag": self.tag,
            "data_dir": str(self.data_dir),
            "pd_unreachable": pd_unreachable,
            "all_ports_closed": all_ports_closed,
            "open_ports": open_ports,
            "data_dir_removed": data_removed,
            "errors": errors,
        }
        (self.evidence_dir / "cleanup.json").write_text(
            json.dumps(_sanitize_value(cleanup_doc, self._redactions), indent=2),
            encoding="utf-8",
        )
        return cleanup_doc

    def write_summary(self, cleanup_doc: dict[str, Any], failure: str | None = None) -> dict[str, Any]:
        summary = {
            "task": "pg_copy_31",
            "storage": "RealTiKV isolated TiUP playground",
            "real_tikv_verified": self._cluster_id > 0,
            "cluster_id": self._cluster_id,
            "restarts_verified": self._restarts_verified,
            "expected_scenarios": EXPECTED_SCENARIO_COUNT,
            "passed": len(self._scenarios),
            "unique": len({s["id"] for s in self._scenarios}),
            "failure": failure,
            "versions": self._versions,
            "unverified_items": self._unverified_items,
            "playground": self._playground_meta,
            "worker_resources": self._worker_resources,
            "scenarios": self._scenarios,
            "cleanup": cleanup_doc,
        }
        sanitized = _sanitize_value(summary, self._redactions)
        (self.evidence_dir / "summary.json").write_text(
            json.dumps(sanitized, ensure_ascii=False, indent=2), encoding="utf-8"
        )
        if not self._observations_file.closed:
            self._observations_file.close()
        return sanitized


def run_self_test() -> None:
    """Offline pure-Python self-test for port reservation, config, safety guards, and codecs."""
    offset, pg_ports = reserve_playground_offset()
    assert 10000 <= offset < 30000, offset
    assert len(pg_ports) == len(PLAYGROUND_BASE_PORTS)
    assert all(p > 2379 and p < 65535 for p in pg_ports), pg_ports
    assert is_port_free(pg_ports[0]), pg_ports[0]

    extra = reserve_free_ports(3, exclude=set(pg_ports))
    assert len(extra) == 3 and len(set(extra)) == 3
    assert set(extra).isdisjoint(pg_ports)

    toml_text = build_tikv_config_toml(pg_ports[3])
    assert f'status-addr = "127.0.0.1:{pg_ports[3]}"' in toml_text
    assert 'reserve-space = "0GB"' in toml_text
    assert 'block-cache-size = "64MB"' in toml_text

    good_tag = f"{TAG_PREFIX}selftest-1234"
    good_dir = tiup_home_dir() / "data" / good_tag
    assert is_owned_data_dir(good_dir, good_tag)
    assert not is_owned_data_dir(Path("/tmp"), good_tag)
    assert not is_owned_data_dir(tiup_home_dir() / "data", good_tag)
    assert not is_owned_data_dir(tiup_home_dir() / "data" / "other-tag", "other-tag")

    sample_rows = [
        ["1", None, "10"],
        ["2", "", "20"],
        ["3", "é", "30"],
        ["4", 'a\tb,c"d\\e\rf\ng', "40"],
        ["5", "\\N", "50"],
    ]
    bin_bytes = build_pgcopy_binary(
        [
            [("int4", int(r[0])), ("text", r[1]), ("int4", int(r[2]))]
            for r in sample_rows
        ]
    )
    assert parse_pgcopy_binary(bin_bytes, ["int4", "text", "int4"]) == sample_rows
    assert parse_pgcopy_text_rows(
        b"1\t\\N\t10\n2\t\t20\n3\t\xc3\xa9\t30\n4\ta\\tb,c\"d\\\\e\\rf\\ng\t40\n5\t\\\\N\t50\n"
    ) == sample_rows
    hdr, csv_rows = parse_pgcopy_csv_rows(
        b'id,v,n\n1,,10\n2,"",20\n3,\xc3\xa9,30\n4,"a\tb,c""d\\e\rf\ng",40\n5,\\N,50\n',
        has_header=True,
    )
    assert hdr == ["id", "v", "n"] and csv_rows == sample_rows

    secret = "postgres://user:realtikv_secret@127.0.0.1:5432/refdb"
    redacted = _sanitize_value({"dsn": secret, "detail": f"err {secret}"}, (secret,))
    assert secret not in json.dumps(redacted)
    assert redacted["dsn"] == "<redacted>"
    print("pg_copy_realtikv.py --self-test ok", flush=True)


def main() -> None:
    if len(sys.argv) == 2 and sys.argv[1] == "--self-test":
        run_self_test()
        return

    assert len(sys.argv) == 3 and sys.argv[1] == "run", (
        "usage: pg_copy_realtikv.py --self-test | pg_copy_realtikv.py run <evidence_dir>"
    )
    evidence_dir = Path(sys.argv[2])
    test_binary = os.environ.get("PG_COPY_31_TEST_BINARY", "")
    assert test_binary and os.path.isfile(test_binary), (
        "PG_COPY_31_TEST_BINARY must point to the compiled astersql-server test executable"
    )

    def _on_signal(signum: int, _frame: Any) -> None:
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGTERM, _on_signal)

    harness = RealTiKVCopyHarness(test_binary=test_binary, evidence_dir=evidence_dir)
    failure: str | None = None
    cleanup_doc: dict[str, Any] = {}
    try:
        harness.run_suite()
    except BaseException as exc:
        failure = repr(exc)
        raise
    finally:
        # Ignore further interrupts while tearing down owned services and data dir.
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        cleanup_doc = harness.cleanup_all()
        summary = harness.write_summary(cleanup_doc, failure=failure)

    assert not cleanup_doc["errors"], f"RealTiKV cleanup failed: {cleanup_doc}"
    assert cleanup_doc["pd_unreachable"], f"PD still reachable: {cleanup_doc}"
    assert cleanup_doc["all_ports_closed"], f"ports still open: {cleanup_doc}"
    assert cleanup_doc["data_dir_removed"], f"owned TiUP data dir not removed: {cleanup_doc}"
    v = summary["versions"]
    print(
        f"pg_copy_31 ok: cluster_id={summary['cluster_id']} "
        f"pd={v.get('pd_version')} tikv={v.get('tikv_versions')} "
        f"libpq={v.get('libpq_version')} scenarios={summary['passed']}/{summary['expected_scenarios']} "
        f"restarts={summary['restarts_verified']} cleanup=ok",
        flush=True,
    )


if __name__ == "__main__":
    main()
