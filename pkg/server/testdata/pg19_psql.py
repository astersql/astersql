# Copyright 2026 AsterSQL.
"""Real psql client end-to-end driver for PG19 Tasks 8-11.

Executes real external `psql` processes against both the PostgreSQL 18.6
reference endpoint and the AsterSQL endpoint (local or RealTiKV) without
mocking clients, SQL, metadata, or transactions.

Supported cases (--case):
  - normal      : Non-interactive -f script with response-driven outer barriers.
  - error_exit  : Non-interactive -f script verifying ON_ERROR_STOP exit code 3.
  - disconnect  : Active disconnect rollback (both clean stdin-close and SIGKILL).
  - interactive : Real PTY line-by-line interactive flow + ON_ERROR_STOP recovery.
"""
from __future__ import annotations

import argparse
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import pty
import re
import select
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
from typing import Any


PSQL_BASE_FLAGS = [
    "-X",
    "-w",
    "-v",
    "ON_ERROR_STOP=1",
    "-v",
    "ON_ERROR_ROLLBACK=off",
    "-v",
    "AUTOCOMMIT=on",
    "-v",
    "VERBOSITY=verbose",
    "-P",
    "pager=off",
    "-P",
    "format=unaligned",
    "-P",
    "null=<SQL_NULL>",
]

PSQL_PROBE_FLAGS = [
    "-X",
    "-w",
    "-v",
    "ON_ERROR_STOP=1",
    "-P",
    "pager=off",
    "-P",
    "format=unaligned",
    "-P",
    "tuples_only=on",
    "-P",
    "null=<SQL_NULL>",
]

PROMPT1_VALUE = "PG19_PROMPT[%x]> "
PROMPT2_VALUE = "PG19_CONT[%x]> "
PROMPT1_RE = re.compile(r"PG19_PROMPT\[([*!?]?)\]> ?$")
PROMPT2_RE = re.compile(r"PG19_CONT\[([*!?]?)\]> ?$")
ANSI_CSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")
ANSI_OSC_RE = re.compile(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
SQLSTATE_RE = re.compile(r"\b([0-9A-Z]{5}):")

CASE_FIXTURES = {
    "normal": "pg19_psql_normal.sql",
    "error_exit": "pg19_psql_error_exit.sql",
    "disconnect": "pg19_psql_disconnect.sql",
    "interactive": "pg19_psql_interactive.sql",
}

EXPECTED_NORMAL_STDOUT_LINES = [
    "CREATE TABLE",
    "INSERT 0 2",
    "id|v",
    "1|base",
    "2|<SQL_NULL>",
    "(2 rows)",
    "BEGIN",
    "UPDATE 1",
    "id|v",
    "1|temporary",
    "2|<SQL_NULL>",
    "(2 rows)",
    "ROLLBACK",
    "id|v",
    "1|base",
    "2|<SQL_NULL>",
    "(2 rows)",
    "PG19_BARRIER_AFTER_ROLLBACK",
    "BEGIN",
    "INSERT 0 1",
    "COMMIT",
    "id|v",
    "1|base",
    "2|<SQL_NULL>",
    "3|committed",
    "(3 rows)",
    "PG19_BARRIER_AFTER_COMMIT",
    "DROP TABLE",
]

EXPECTED_ERROR_EXIT_STDOUT_LINES = [
    "CREATE TABLE",
    "INSERT 0 1",
    "BEGIN",
    "INSERT 0 1",
]


class PreparationError(RuntimeError):
    """Fail-closed prerequisite or environment error (never a skip)."""


class CaseTimeoutError(RuntimeError):
    """External client or barrier timeout classified as timeout."""


class CaseExecutionException(RuntimeError):
    """Unexpected external process failure (exit 1/2, signal, I/O)."""


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def redact_dsn(dsn: str) -> str:
    trimmed = dsn.strip()
    if trimmed.startswith(("postgres://", "postgresql://")):
        scheme_end = trimmed.find("://")
        if scheme_end != -1:
            scheme = trimmed[: scheme_end + 3]
            rest = trimmed[scheme_end + 3 :]
            at_pos = rest.find("@")
            if at_pos != -1:
                return f"{scheme}<redacted>@{rest[at_pos + 1 :]}"
    parts: list[str] = []
    for token in trimmed.split():
        if "=" in token:
            key, _ = token.split("=", 1)
            lower = key.lower()
            if "pass" in lower or "secret" in lower or "token" in lower:
                parts.append(f"{key}=<redacted>")
                continue
        parts.append(token)
    return " ".join(parts)


def sanitize_text(text: str, secrets: list[str]) -> str:
    out = text
    for secret in secrets:
        if secret:
            out = out.replace(secret, redact_dsn(secret))
    return out


def redact_argv(argv: list[str], secrets: list[str]) -> list[str]:
    return [sanitize_text(arg, secrets) for arg in argv]


def build_clean_env(interactive: bool = False) -> dict[str, str]:
    """Strip all inherited PG* and PSQLRC env vars so user rc/env cannot interfere."""
    env: dict[str, str] = {}
    blocked_exact = {
        "PSQLRC",
        "PSQL_EDITOR",
        "PSQL_PAGER",
        "PAGER",
        "PSQL_HISTORY",
    }
    for key, value in os.environ.items():
        if key.startswith("PG") or key in blocked_exact:
            continue
        env[key] = value
    env["LC_ALL"] = "C"
    env["LANG"] = "C"
    env["TZ"] = "UTC"
    env["PSQL_HISTORY"] = "/dev/null"
    if interactive:
        env["TERM"] = "dumb"
        env["COLUMNS"] = "200"
        env["LINES"] = "24"
    return env


def sanitize_ident(raw: str) -> str:
    out = re.sub(r"[^a-z0-9_]", "_", raw.lower())
    if not out or out[0].isdigit():
        out = "r" + out
    return out


def make_run_table(case_slug: str, run_id: str, suffix: str = "") -> str:
    base = f"pg19_psql_{sanitize_ident(case_slug)}_{sanitize_ident(run_id)}"
    if suffix:
        base = f"{base}_{sanitize_ident(suffix)}"
    if len(base) > 58:
        digest = hashlib.sha256(f"{case_slug}:{run_id}:{suffix}".encode("utf-8")).hexdigest()[:8]
        base = f"{base[:49]}_{digest}"
    qualified = f"public.{base}"
    if not re.fullmatch(r"public\.[a-z][a-z0-9_]{0,62}", qualified):
        raise PreparationError(f"unsafe generated SQL table identifier: {qualified!r}")
    return qualified


def load_config() -> dict[str, Any]:
    raw_path = os.environ.get("PG19_CONFIG")
    if not raw_path:
        raise PreparationError("PG19_CONFIG environment variable is not set")
    cfg_path = Path(raw_path)
    if not cfg_path.is_absolute():
        raise PreparationError("PG19_CONFIG must be an absolute path")
    if not cfg_path.is_file():
        raise PreparationError(f"PG19_CONFIG file does not exist: {cfg_path}")
    try:
        data = json.loads(cfg_path.read_text(encoding="utf-8"))
    except Exception as exc:
        raise PreparationError(f"failed to parse PG19_CONFIG JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise PreparationError("PG19_CONFIG JSON root must be an object")

    for req_str in ("reference_dsn", "aster_dsn", "evidence_dir", "run_id"):
        val = data.get(req_str)
        if not isinstance(val, str) or not val.strip():
            raise PreparationError(f"PG19_CONFIG missing required string field '{req_str}'")
    if not Path(data["evidence_dir"]).is_absolute():
        raise PreparationError("PG19_CONFIG 'evidence_dir' must be an absolute path")
    for req_int in ("timeout_seconds", "cleanup_timeout_seconds"):
        val = data.get(req_int)
        if type(val) is not int or val <= 0:
            raise PreparationError(f"PG19_CONFIG requires positive integer '{req_int}'")
    return data


def resolve_psql_binary(config: dict[str, Any]) -> Path:
    client_path = config.get("client_path")
    if isinstance(client_path, str) and client_path.strip():
        candidate = Path(client_path.strip()).expanduser()
        if not candidate.is_file() or not os.access(candidate, os.X_OK):
            raise PreparationError(
                f"configured client_path is not an executable file: {candidate}"
            )
        return Path(os.path.realpath(candidate))
    found = shutil.which("psql")
    if not found:
        raise PreparationError("psql binary not found in PATH and client_path not configured")
    return Path(os.path.realpath(found))


def inspect_linked_libpq(psql_bin: Path) -> dict[str, Any]:
    tool = "otool" if sys.platform == "darwin" else "ldd"
    argv = ["otool", "-L", str(psql_bin)] if tool == "otool" else ["ldd", str(psql_bin)]
    result: dict[str, Any] = {
        "inspector": tool,
        "collected": False,
        "libraries": [],
        "note": None,
    }
    if not shutil.which(tool):
        result["note"] = f"{tool} unavailable"
        return result
    try:
        proc = subprocess.run(
            argv,
            env=build_clean_env(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=10,
            check=False,
        )
    except Exception as exc:
        result["note"] = f"{tool} invocation failed: {exc}"
        return result
    if proc.returncode != 0:
        result["note"] = f"{tool} exited {proc.returncode}"
        return result
    result["collected"] = True
    libs: list[dict[str, Any]] = []
    for raw_line in proc.stdout.splitlines():
        line = raw_line.strip()
        if "libpq" not in line:
            continue
        resolved_path: str | None = None
        if tool == "otool":
            candidate = line.split(" (", 1)[0].strip()
            if candidate.startswith("@loader_path/"):
                candidate = str(psql_bin.parent / candidate[len("@loader_path/") :])
            elif candidate.startswith("@executable_path/"):
                candidate = str(psql_bin.parent / candidate[len("@executable_path/") :])
            if os.path.isabs(candidate) and os.path.isfile(candidate):
                resolved_path = os.path.realpath(candidate)
            else:
                # Try common sibling ../lib layout for @rpath/libpq*.dylib
                basename = Path(candidate).name
                sibling = psql_bin.parent.parent / "lib" / basename
                if sibling.is_file():
                    resolved_path = os.path.realpath(sibling)
        else:
            if "=>" in line:
                right = line.split("=>", 1)[1].strip().split(" ", 1)[0].strip()
                if os.path.isabs(right) and os.path.isfile(right):
                    resolved_path = os.path.realpath(right)
            else:
                first = line.split(" ", 1)[0].strip()
                if os.path.isabs(first) and os.path.isfile(first):
                    resolved_path = os.path.realpath(first)
        libs.append(
            {
                "raw_line": line,
                "resolved_path": resolved_path or "uncollected",
                "sha256": sha256_file(Path(resolved_path)) if resolved_path else "uncollected",
            }
        )
    result["libraries"] = libs
    return result


def collect_psql_metadata(psql_bin: Path) -> dict[str, Any]:
    try:
        proc = subprocess.run(
            [str(psql_bin), "--version"],
            env=build_clean_env(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=10,
            check=False,
        )
    except Exception as exc:
        raise PreparationError(f"failed to execute psql --version: {exc}") from exc
    if proc.returncode != 0:
        raise PreparationError(
            f"psql --version exited with {proc.returncode}: {proc.stderr.strip()}"
        )
    ver_out = proc.stdout.strip()
    match = re.search(r"psql\s+\(PostgreSQL\)\s+([^\s]+)", ver_out)
    parsed = match.group(1) if match else "uncollected"
    return {
        "name": "psql",
        "target_version": "18.0",
        "executable_path": str(psql_bin),
        "executable_sha256": sha256_file(psql_bin),
        "version_output": ver_out,
        "parsed_version": parsed,
        "linked_libpq": inspect_linked_libpq(psql_bin),
        "fixed_flags": list(PSQL_BASE_FLAGS),
        "python_version": sys.version,
    }


def run_simple_psql(
    psql_bin: Path,
    dsn: str,
    sql: str,
    timeout_seconds: float,
    flags: list[str] | None = None,
) -> dict[str, Any]:
    argv = [str(psql_bin)] + (flags if flags is not None else list(PSQL_BASE_FLAGS)) + [
        "-d",
        dsn,
        "-c",
        sql,
    ]
    start = time.monotonic()
    try:
        proc = subprocess.run(
            argv,
            env=build_clean_env(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout_seconds,
            check=False,
        )
        elapsed_ms = int((time.monotonic() - start) * 1000)
        return {
            "argv": argv,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
            "exit_code": proc.returncode,
            "timed_out": False,
            "duration_ms": elapsed_ms,
        }
    except subprocess.TimeoutExpired as exc:
        elapsed_ms = int((time.monotonic() - start) * 1000)
        out = exc.stdout.decode("utf-8", errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        err = exc.stderr.decode("utf-8", errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        return {
            "argv": argv,
            "stdout": out,
            "stderr": err,
            "exit_code": None,
            "timed_out": True,
            "duration_ms": elapsed_ms,
        }


def probe_endpoint(
    psql_bin: Path,
    dsn: str,
    side: str,
    timeout_seconds: float,
    secrets: list[str],
) -> dict[str, Any]:
    probe_timeout = min(timeout_seconds, 15.0)
    ver_res = run_simple_psql(psql_bin, dsn, "SELECT version();", probe_timeout, PSQL_PROBE_FLAGS)
    if ver_res["timed_out"] or ver_res["exit_code"] != 0:
        err_msg = sanitize_text(ver_res["stderr"].strip(), secrets)
        raise PreparationError(
            f"{side} endpoint probe failed (exit={ver_res['exit_code']}, "
            f"timed_out={ver_res['timed_out']}): {err_msg}"
        )
    version_str = ver_res["stdout"].strip()

    settings: dict[str, str] = {}
    for guc in (
        "server_version_num",
        "server_encoding",
        "client_encoding",
        "TimeZone",
        "search_path",
        "transaction_isolation",
    ):
        res = run_simple_psql(psql_bin, dsn, f"SHOW {guc};", probe_timeout, PSQL_PROBE_FLAGS)
        if not res["timed_out"] and res["exit_code"] == 0 and res["stdout"].strip():
            settings[guc] = res["stdout"].strip().splitlines()[0].strip()
        else:
            settings[guc] = "uncollected"

    db_res = run_simple_psql(
        psql_bin, dsn, "SELECT current_database(), current_user;", probe_timeout, PSQL_PROBE_FLAGS
    )
    current_db = "uncollected"
    current_user = "uncollected"
    if not db_res["timed_out"] and db_res["exit_code"] == 0 and db_res["stdout"].strip():
        parts = db_res["stdout"].strip().splitlines()[0].split("|", 1)
        if len(parts) == 2:
            current_db, current_user = parts[0], parts[1]

    info: dict[str, Any] = {
        "side": side,
        "dsn_redacted": redact_dsn(dsn),
        "version": version_str,
        "server_version_num": settings["server_version_num"],
        "server_encoding": settings["server_encoding"],
        "client_encoding": settings["client_encoding"],
        "timezone": settings["TimeZone"],
        "search_path": settings["search_path"],
        "transaction_isolation": settings["transaction_isolation"],
        "current_database": current_db,
        "current_user": current_user,
    }

    if side == "reference":
        ver_num_raw = settings["server_version_num"]
        ver_num = int(ver_num_raw) if ver_num_raw.isdigit() else 0
        if ver_num < 180000:
            raise PreparationError(
                f"reference endpoint must be PostgreSQL 18.x (target 18.6); "
                f"got version={version_str!r}, server_version_num={ver_num_raw!r}"
            )
        is_18_6 = ver_num == 180006 and version_str.startswith("PostgreSQL 18.6")
        info["target_pg18_6_match"] = is_18_6
        if not is_18_6:
            info["diagnostic_note"] = (
                f"reference is {version_str!r} (server_version_num={ver_num_raw}); "
                "non-18.6 is diagnostic only and does not substitute for PG 18.6 target"
            )
    return info


def parse_unaligned_select(stdout: str) -> dict[str, Any]:
    lines = [ln for ln in stdout.replace("\r\n", "\n").splitlines() if ln != ""]
    if len(lines) < 2:
        return {"header": None, "rows": [], "footer": None, "raw_lines": lines}
    header = lines[0]
    footer = lines[-1] if re.fullmatch(r"\(\d+ rows?\)", lines[-1]) else None
    body = lines[1:-1] if footer is not None else lines[1:]
    rows = [ln.split("|") for ln in body]
    return {"header": header, "rows": rows, "footer": footer, "raw_lines": lines}


def observe_table_rows(
    psql_bin: Path,
    dsn: str,
    table: str,
    timeout_seconds: float,
    secrets: list[str],
) -> dict[str, Any]:
    sql = f"SELECT id, v FROM {table} ORDER BY id;"
    res = run_simple_psql(psql_bin, dsn, sql, timeout_seconds, PSQL_BASE_FLAGS)
    parsed = parse_unaligned_select(res["stdout"])
    return {
        "sql": sql,
        "command": redact_argv(res["argv"], secrets),
        "exit_code": res["exit_code"],
        "timed_out": res["timed_out"],
        "duration_ms": res["duration_ms"],
        "stdout": sanitize_text(res["stdout"], secrets),
        "stderr": sanitize_text(res["stderr"], secrets),
        "header": parsed["header"],
        "rows": parsed["rows"],
        "footer": parsed["footer"],
    }


def verify_table_absent(
    psql_bin: Path,
    dsn: str,
    table: str,
    timeout_seconds: float,
    secrets: list[str],
) -> dict[str, Any]:
    sql = f"SELECT 1 FROM {table} LIMIT 0;"
    res = run_simple_psql(psql_bin, dsn, sql, timeout_seconds, PSQL_BASE_FLAGS)
    stderr_clean = sanitize_text(res["stderr"], secrets)
    sqlstate = extract_sqlstate(stderr_clean)
    lower_err = stderr_clean.lower()
    absent = (
        not res["timed_out"]
        and res["exit_code"] == 3
        and (
            sqlstate == "42P01"
            or "does not exist" in lower_err
            or "doesn't exist" in lower_err
        )
    )
    return {
        "sql": sql,
        "exit_code": res["exit_code"],
        "timed_out": res["timed_out"],
        "sqlstate": sqlstate,
        "stderr": stderr_clean,
        "absent": absent,
    }


def extract_sqlstate(stderr_text: str) -> str:
    match = SQLSTATE_RE.search(stderr_text)
    return match.group(1) if match else ""


def extract_command_tags(lines: list[str]) -> list[str]:
    prefixes = (
        "CREATE TABLE",
        "DROP TABLE",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "INSERT ",
        "UPDATE ",
        "DELETE ",
    )
    return [ln for ln in lines if ln.startswith(prefixes)]


def append_jsonl(evidence_dir: Path, side: str, record: dict[str, Any]) -> None:
    evidence_dir.mkdir(parents=True, exist_ok=True)
    target = evidence_dir / f"{side}.jsonl"
    with target.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(record, sort_keys=True) + "\n")
        fh.flush()
        os.fsync(fh.fileno())


def write_json_atomic(path: Path, payload: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    with tmp.open("w", encoding="utf-8") as fh:
        json.dump(payload, fh, indent=2, sort_keys=True)
        fh.write("\n")
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, path)


class BarrierServer:
    """Response-driven AF_UNIX barrier for coordinating psql -f scripts without sleeps."""

    def __init__(self) -> None:
        base_dir = "/tmp" if os.path.isdir("/tmp") else tempfile.gettempdir()
        self.dir_path = Path(tempfile.mkdtemp(prefix="pg19b_", dir=base_dir))
        os.chmod(self.dir_path, 0o700)
        self.sock_path = self.dir_path / "b.sock"
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.bind(str(self.sock_path))
        os.chmod(self.sock_path, 0o600)
        self.sock.listen(4)
        self.sock.settimeout(0.1)
        self._active_conn: socket.socket | None = None

    def psql_command(self, token: str) -> str:
        helper = (
            "import socket,sys;"
            "s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM);"
            "s.connect(sys.argv[1]);"
            "s.sendall(sys.argv[2].encode());"
            'assert s.recv(16)==b"GO";'
            "s.close()"
        )
        return (
            f"\\! {shlex.quote(sys.executable)} -E -c {shlex.quote(helper)} "
            f"{shlex.quote(str(self.sock_path))} {shlex.quote(token)}"
        )

    def wait_for_barrier(
        self, proc: subprocess.Popen[bytes], deadline: float
    ) -> tuple[str | None, socket.socket | None]:
        while time.monotonic() < deadline:
            try:
                conn, _ = self.sock.accept()
            except socket.timeout:
                if proc.poll() is not None:
                    return None, None
                continue
            conn.settimeout(5.0)
            data = conn.recv(256)
            token = data.decode("utf-8", errors="replace").strip()
            self._active_conn = conn
            return token, conn
        raise CaseTimeoutError("timed out waiting for psql outer response barrier")

    def release(self, conn: socket.socket | None) -> None:
        if conn is None:
            return
        try:
            conn.sendall(b"GO")
        except OSError:
            pass
        try:
            conn.close()
        except OSError:
            pass
        if self._active_conn is conn:
            self._active_conn = None

    def close(self) -> None:
        if self._active_conn is not None:
            try:
                self._active_conn.close()
            except OSError:
                pass
            self._active_conn = None
        try:
            self.sock.close()
        except OSError:
            pass
        try:
            if self.sock_path.exists():
                self.sock_path.unlink()
        except OSError:
            pass
        try:
            if self.dir_path.exists():
                self.dir_path.rmdir()
        except OSError:
            pass


def start_pipe_drainers(
    proc: subprocess.Popen[bytes],
) -> tuple[threading.Thread, threading.Thread, dict[str, bytes]]:
    buf: dict[str, bytes] = {"stdout": b"", "stderr": b""}

    def drain(stream: Any, key: str) -> None:
        if stream is None:
            return
        chunks: list[bytes] = []
        try:
            while True:
                data = stream.read(4096)
                if not data:
                    break
                chunks.append(data)
        finally:
            try:
                stream.close()
            except OSError:
                pass
            buf[key] = b"".join(chunks)

    t_out = threading.Thread(target=drain, args=(proc.stdout, "stdout"), daemon=True)
    t_err = threading.Thread(target=drain, args=(proc.stderr, "stderr"), daemon=True)
    t_out.start()
    t_err.start()
    return t_out, t_err, buf


def render_sql_fixture(
    fixture_path: Path,
    table: str,
    output_path: Path,
    barrier: BarrierServer | None = None,
) -> tuple[Path, list[str]]:
    raw_lines = fixture_path.read_text(encoding="utf-8").splitlines()
    rendered_lines: list[str] = []
    for line in raw_lines:
        replaced = line.replace(":pg19_table", table)
        stripped = replaced.strip()
        if barrier is not None and stripped.startswith("-- PG19_OUTER_BARRIER:"):
            token = stripped.split(":", 1)[1].strip()
            rendered_lines.append(barrier.psql_command(token))
        else:
            rendered_lines.append(replaced)
    output_path.write_text("\n".join(rendered_lines) + "\n", encoding="utf-8")
    return output_path, rendered_lines


class AssertionRecorder:
    def __init__(self) -> None:
        self.items: list[dict[str, Any]] = []
        self.failed_messages: list[str] = []
        self.exceptions: list[str] = []
        self.timeouts: list[str] = []

    def check(self, name: str, condition: bool, detail: str = "") -> bool:
        self.items.append({"name": name, "passed": bool(condition), "detail": detail})
        if not condition:
            msg = f"{name}: {detail}" if detail else name
            self.failed_messages.append(msg)
        return bool(condition)

    def record_exception(self, msg: str) -> None:
        self.exceptions.append(msg)

    def record_timeout(self, msg: str) -> None:
        self.timeouts.append(msg)

    @property
    def assertion_count(self) -> int:
        return len(self.items)

    @property
    def failure_count(self) -> int:
        return len(self.failed_messages)


def execute_normal_side(
    psql_bin: Path,
    dsn: str,
    side: str,
    table: str,
    fixture_path: Path,
    work_dir: Path,
    evidence_dir: Path,
    run_id: str,
    case_id: str,
    timeout_seconds: float,
    cleanup_timeout: float,
    secrets: list[str],
    recorder: AssertionRecorder,
) -> dict[str, Any]:
    barrier = BarrierServer()
    rendered_path = work_dir / f"normal_{side}.sql"
    render_sql_fixture(fixture_path, table, rendered_path, barrier=barrier)

    argv = [str(psql_bin)] + list(PSQL_BASE_FLAGS) + ["-d", dsn, "-f", str(rendered_path)]
    start = time.monotonic()
    deadline = start + timeout_seconds
    proc: subprocess.Popen[bytes] | None = None
    barriers_seen: list[str] = []
    observer_checks: dict[str, dict[str, Any]] = {}
    timed_out = False

    try:
        proc = subprocess.Popen(
            argv,
            env=build_clean_env(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        t_out, t_err, pipe_buf = start_pipe_drainers(proc)

        for _ in range(2):
            token, conn = barrier.wait_for_barrier(proc, deadline)
            if token is None:
                break
            barriers_seen.append(token)
            try:
                obs_timeout = min(cleanup_timeout, max(2.0, deadline - time.monotonic()))
                observer_checks[token] = observe_table_rows(
                    psql_bin, dsn, table, obs_timeout, secrets
                )
            finally:
                barrier.release(conn)

        remaining = max(0.5, deadline - time.monotonic())
        try:
            proc.wait(timeout=remaining)
        except subprocess.TimeoutExpired:
            timed_out = True
            kill_process_group(proc)
            proc.wait(timeout=5)

        t_out.join(timeout=5)
        t_err.join(timeout=5)
        stdout_text = sanitize_text(pipe_buf["stdout"].decode("utf-8", errors="replace"), secrets)
        stderr_text = sanitize_text(pipe_buf["stderr"].decode("utf-8", errors="replace"), secrets)
        exit_code = proc.returncode
    except CaseTimeoutError as exc:
        timed_out = True
        if proc is not None and proc.poll() is None:
            kill_process_group(proc)
            try:
                proc.wait(timeout=5)
            except Exception:
                pass
        recorder.record_timeout(f"{side}: {exc}")
        stdout_text = ""
        stderr_text = str(exc)
        exit_code = proc.returncode if proc is not None else None
    finally:
        barrier.close()

    duration_ms = int((time.monotonic() - start) * 1000)
    stdout_lines = [ln for ln in stdout_text.replace("\r\n", "\n").splitlines() if ln != ""]
    post_drop_absent = verify_table_absent(
        psql_bin, dsn, table, min(cleanup_timeout, 15.0), secrets
    )

    outcome = "collected"
    if timed_out:
        outcome = "timeout"
        recorder.record_timeout(f"{side}: psql normal timed out after {timeout_seconds}s")
    elif exit_code is None or exit_code < 0 or exit_code in (1, 2):
        outcome = "exception"
        recorder.record_exception(
            f"{side}: psql normal abnormal exit_code={exit_code}, stderr={stderr_text.strip()!r}"
        )

    recorder.check(
        f"{side}.normal.exit_code_zero",
        not timed_out and exit_code == 0,
        f"expected exit 0, got {exit_code}; stderr={stderr_text.strip()!r}",
    )
    recorder.check(
        f"{side}.normal.stderr_no_error",
        "ERROR:" not in stderr_text,
        f"unexpected ERROR in stderr: {stderr_text.strip()!r}",
    )
    recorder.check(
        f"{side}.normal.barriers_order",
        barriers_seen == ["after_rollback", "after_commit"],
        f"expected barriers ['after_rollback', 'after_commit'], got {barriers_seen}",
    )

    rb_obs = observer_checks.get("after_rollback")
    recorder.check(
        f"{side}.normal.observer_after_rollback",
        rb_obs is not None
        and rb_obs["exit_code"] == 0
        and rb_obs["header"] == "id|v"
        and rb_obs["rows"] == [["1", "base"], ["2", "<SQL_NULL>"]],
        f"observer after_rollback={rb_obs}",
    )
    cm_obs = observer_checks.get("after_commit")
    recorder.check(
        f"{side}.normal.observer_after_commit",
        cm_obs is not None
        and cm_obs["exit_code"] == 0
        and cm_obs["header"] == "id|v"
        and cm_obs["rows"] == [["1", "base"], ["2", "<SQL_NULL>"], ["3", "committed"]],
        f"observer after_commit={cm_obs}",
    )
    recorder.check(
        f"{side}.normal.stdout_exact_sequence",
        stdout_lines == EXPECTED_NORMAL_STDOUT_LINES,
        f"expected {EXPECTED_NORMAL_STDOUT_LINES}, got {stdout_lines}",
    )
    recorder.check(
        f"{side}.normal.table_dropped_after_script",
        post_drop_absent["absent"],
        f"post-drop table absence check={post_drop_absent}",
    )

    record = {
        "run_id": run_id,
        "case_id": case_id,
        "side": side,
        "step": "normal_script",
        "sql_order": 1,
        "sql_fixture": fixture_path.name,
        "command": redact_argv(argv, secrets),
        "stdout": stdout_text,
        "stdout_lines": stdout_lines,
        "stderr": stderr_text,
        "exit_code": exit_code,
        "signal": -exit_code if isinstance(exit_code, int) and exit_code < 0 else None,
        "timed_out": timed_out,
        "sqlstate": extract_sqlstate(stderr_text),
        "txn_state": "I" if exit_code == 0 else "uncollected",
        "command_tags": extract_command_tags(stdout_lines),
        "barriers_seen": barriers_seen,
        "observer_checks": observer_checks,
        "post_drop_absent": post_drop_absent,
        "wire_fields": "uncollected",
        "duration_ms": duration_ms,
        "outcome": outcome,
    }
    append_jsonl(evidence_dir, side, record)
    return record


def run_case_normal(
    config: dict[str, Any],
    psql_bin: Path,
    work_dir: Path,
    evidence_dir: Path,
    secrets: list[str],
    recorder: AssertionRecorder,
    tables_to_clean: list[str],
) -> dict[str, Any]:
    fixture_path = Path(__file__).with_name(CASE_FIXTURES["normal"])
    table = make_run_table("normal", config["run_id"])
    tables_to_clean.append(table)
    case_id = "pg19_psql_normal"

    ref_rec = execute_normal_side(
        psql_bin,
        config["reference_dsn"],
        "reference",
        table,
        fixture_path,
        work_dir,
        evidence_dir,
        config["run_id"],
        case_id,
        float(config["timeout_seconds"]),
        float(config["cleanup_timeout_seconds"]),
        secrets,
        recorder,
    )
    aster_rec = execute_normal_side(
        psql_bin,
        config["aster_dsn"],
        "aster",
        table,
        fixture_path,
        work_dir,
        evidence_dir,
        config["run_id"],
        case_id,
        float(config["timeout_seconds"]),
        float(config["cleanup_timeout_seconds"]),
        secrets,
        recorder,
    )

    recorder.check(
        "cross.normal.stdout_lines_match",
        aster_rec["stdout_lines"] == ref_rec["stdout_lines"],
        f"aster={aster_rec['stdout_lines']} != ref={ref_rec['stdout_lines']}",
    )
    recorder.check(
        "cross.normal.observer_after_rollback_match",
        aster_rec["observer_checks"].get("after_rollback", {}).get("rows")
        == ref_rec["observer_checks"].get("after_rollback", {}).get("rows"),
        "observer after_rollback rows differ between aster and reference",
    )
    recorder.check(
        "cross.normal.observer_after_commit_match",
        aster_rec["observer_checks"].get("after_commit", {}).get("rows")
        == ref_rec["observer_checks"].get("after_commit", {}).get("rows"),
        "observer after_commit rows differ between aster and reference",
    )
    return {"reference": ref_rec, "aster": aster_rec}


def execute_error_exit_side(
    psql_bin: Path,
    dsn: str,
    side: str,
    table: str,
    fixture_path: Path,
    work_dir: Path,
    evidence_dir: Path,
    run_id: str,
    case_id: str,
    timeout_seconds: float,
    cleanup_timeout: float,
    secrets: list[str],
    recorder: AssertionRecorder,
) -> dict[str, Any]:
    rendered_path = work_dir / f"error_exit_{side}.sql"
    _, rendered_lines = render_sql_fixture(fixture_path, table, rendered_path, barrier=None)
    expected_error_line = next(
        (idx + 1 for idx, line in enumerate(rendered_lines) if "(1, 'dup')" in line),
        None,
    )
    if expected_error_line is None:
        raise PreparationError("pg19_psql_error_exit.sql missing duplicate PK statement (1, 'dup')")

    argv = [str(psql_bin)] + list(PSQL_BASE_FLAGS) + ["-d", dsn, "-f", str(rendered_path)]
    start = time.monotonic()
    timed_out = False
    try:
        proc = subprocess.run(
            argv,
            env=build_clean_env(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout_seconds,
            check=False,
        )
        stdout_text = sanitize_text(proc.stdout, secrets)
        stderr_text = sanitize_text(proc.stderr, secrets)
        exit_code: int | None = proc.returncode
    except subprocess.TimeoutExpired as exc:
        timed_out = True
        raw_out = exc.stdout.decode("utf-8", errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        raw_err = exc.stderr.decode("utf-8", errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        stdout_text = sanitize_text(raw_out, secrets)
        stderr_text = sanitize_text(raw_err, secrets)
        exit_code = None
    duration_ms = int((time.monotonic() - start) * 1000)

    stdout_lines = [ln for ln in stdout_text.replace("\r\n", "\n").splitlines() if ln != ""]
    sqlstate = extract_sqlstate(stderr_text)
    line_marker = f":{expected_error_line}:"

    outcome = "collected"
    if timed_out:
        outcome = "timeout"
        recorder.record_timeout(f"{side}: psql error_exit timed out after {timeout_seconds}s")
    elif exit_code is None or exit_code < 0 or exit_code in (1, 2):
        outcome = "exception"
        recorder.record_exception(
            f"{side}: psql error_exit classified as exception (exit_code={exit_code}); "
            f"exit 1/2 or signal is never acceptable: stderr={stderr_text.strip()!r}"
        )

    recorder.check(
        f"{side}.error_exit.exit_code_is_3",
        not timed_out and exit_code == 3,
        f"expected ON_ERROR_STOP exit code 3, got {exit_code}; stderr={stderr_text.strip()!r}",
    )
    recorder.check(
        f"{side}.error_exit.stderr_has_23505",
        "23505" in stderr_text and sqlstate == "23505",
        f"expected SQLSTATE 23505 in stderr, got sqlstate={sqlstate!r}, stderr={stderr_text.strip()!r}",
    )
    recorder.check(
        f"{side}.error_exit.stderr_has_script_line_number",
        line_marker in stderr_text,
        f"expected script line marker {line_marker!r} in stderr={stderr_text.strip()!r}",
    )
    recorder.check(
        f"{side}.error_exit.stopped_before_id3_commit_and_marker",
        stdout_lines == EXPECTED_ERROR_EXIT_STDOUT_LINES
        and "COMMIT" not in stdout_text
        and "PG19_ERROR_EXIT_SHOULD_NOT_EXECUTE" not in stdout_text,
        f"expected stdout lines {EXPECTED_ERROR_EXIT_STDOUT_LINES}, got {stdout_lines}",
    )

    observer = observe_table_rows(psql_bin, dsn, table, min(cleanup_timeout, 15.0), secrets)
    recorder.check(
        f"{side}.error_exit.observer_only_committed_id1",
        observer["exit_code"] == 0
        and observer["header"] == "id|v"
        and observer["rows"] == [["1", "base"]],
        f"expected observer to see only (1, 'base'), got {observer}",
    )

    record = {
        "run_id": run_id,
        "case_id": case_id,
        "side": side,
        "step": "error_exit_script",
        "sql_order": 1,
        "sql_fixture": fixture_path.name,
        "expected_error_line": expected_error_line,
        "command": redact_argv(argv, secrets),
        "stdout": stdout_text,
        "stdout_lines": stdout_lines,
        "stderr": stderr_text,
        "exit_code": exit_code,
        "signal": -exit_code if isinstance(exit_code, int) and exit_code < 0 else None,
        "timed_out": timed_out,
        "sqlstate": sqlstate,
        "txn_state": "E_then_terminated" if exit_code == 3 else "uncollected",
        "command_tags": extract_command_tags(stdout_lines),
        "observer_checks": {"after_error_exit": observer},
        "wire_fields": "uncollected",
        "duration_ms": duration_ms,
        "outcome": outcome,
    }
    append_jsonl(evidence_dir, side, record)
    return record


def run_case_error_exit(
    config: dict[str, Any],
    psql_bin: Path,
    work_dir: Path,
    evidence_dir: Path,
    secrets: list[str],
    recorder: AssertionRecorder,
    tables_to_clean: list[str],
) -> dict[str, Any]:
    fixture_path = Path(__file__).with_name(CASE_FIXTURES["error_exit"])
    table = make_run_table("error_exit", config["run_id"])
    tables_to_clean.append(table)
    case_id = "pg19_psql_error_exit"

    ref_rec = execute_error_exit_side(
        psql_bin,
        config["reference_dsn"],
        "reference",
        table,
        fixture_path,
        work_dir,
        evidence_dir,
        config["run_id"],
        case_id,
        float(config["timeout_seconds"]),
        float(config["cleanup_timeout_seconds"]),
        secrets,
        recorder,
    )
    aster_rec = execute_error_exit_side(
        psql_bin,
        config["aster_dsn"],
        "aster",
        table,
        fixture_path,
        work_dir,
        evidence_dir,
        config["run_id"],
        case_id,
        float(config["timeout_seconds"]),
        float(config["cleanup_timeout_seconds"]),
        secrets,
        recorder,
    )

    recorder.check(
        "cross.error_exit.exit_codes_match_3",
        aster_rec["exit_code"] == 3 and ref_rec["exit_code"] == 3,
        f"aster={aster_rec['exit_code']}, ref={ref_rec['exit_code']}",
    )
    recorder.check(
        "cross.error_exit.sqlstate_match_23505",
        aster_rec["sqlstate"] == "23505" and ref_rec["sqlstate"] == "23505",
        f"aster={aster_rec['sqlstate']!r}, ref={ref_rec['sqlstate']!r}",
    )
    recorder.check(
        "cross.error_exit.stdout_lines_match",
        aster_rec["stdout_lines"] == ref_rec["stdout_lines"],
        f"aster={aster_rec['stdout_lines']}, ref={ref_rec['stdout_lines']}",
    )
    recorder.check(
        "cross.error_exit.observer_rows_match",
        aster_rec["observer_checks"]["after_error_exit"]["rows"]
        == ref_rec["observer_checks"]["after_error_exit"]["rows"]
        == [["1", "base"]],
        "observer rows after error_exit differ between aster and reference",
    )
    return {"reference": ref_rec, "aster": aster_rec}


def kill_process_group(proc: subprocess.Popen[Any]) -> None:
    """Terminate ONLY the dedicated child process group (never parent or DB server)."""
    pid = proc.pid
    if pid <= 0 or pid == os.getpid():
        return
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except PermissionError:
        try:
            proc.kill()
        except OSError:
            pass


def poll_observer_for_only_base_row(
    psql_bin: Path,
    dsn: str,
    table: str,
    cleanup_timeout: float,
    secrets: list[str],
) -> tuple[dict[str, Any], int]:
    """Poll independent observer within frozen cleanup_timeout_seconds until rollback is visible."""
    start = time.monotonic()
    deadline = start + cleanup_timeout
    last_obs: dict[str, Any] = {}
    while True:
        remaining = max(1.0, deadline - time.monotonic())
        last_obs = observe_table_rows(psql_bin, dsn, table, min(remaining, 5.0), secrets)
        if (
            not last_obs["timed_out"]
            and last_obs["exit_code"] == 0
            and last_obs["header"] == "id|v"
            and last_obs["rows"] == [["1", "base"]]
        ):
            return last_obs, int((time.monotonic() - start) * 1000)
        if time.monotonic() >= deadline:
            return last_obs, int((time.monotonic() - start) * 1000)
        time.sleep(0.05)


def execute_disconnect_subphase(
    mode: str,
    psql_bin: Path,
    dsn: str,
    side: str,
    table: str,
    fixture_path: Path,
    work_dir: Path,
    evidence_dir: Path,
    run_id: str,
    case_id: str,
    timeout_seconds: float,
    cleanup_timeout: float,
    secrets: list[str],
    recorder: AssertionRecorder,
) -> dict[str, Any]:
    """Run either 'clean_stdin_close' or 'abrupt_termination' disconnect rollback verification."""
    barrier = BarrierServer()
    rendered_path = work_dir / f"disconnect_{mode}_{side}.sql"
    _, rendered_lines = render_sql_fixture(fixture_path, table, rendered_path, barrier=barrier)

    if mode == "clean_stdin_close":
        argv = [str(psql_bin)] + list(PSQL_BASE_FLAGS) + ["-d", dsn]
    else:
        argv = [str(psql_bin)] + list(PSQL_BASE_FLAGS) + ["-d", dsn, "-f", str(rendered_path)]

    start = time.monotonic()
    deadline = start + timeout_seconds
    proc: subprocess.Popen[bytes] | None = None
    barrier_token: str | None = None
    during_observer: dict[str, Any] | None = None
    timed_out = False
    stdout_text = ""
    stderr_text = ""
    exit_code: int | None = None
    termination_method = "stdin_eof" if mode == "clean_stdin_close" else "SIGKILL_child_pgroup"

    try:
        proc = subprocess.Popen(
            argv,
            env=build_clean_env(),
            stdin=subprocess.PIPE if mode == "clean_stdin_close" else subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        t_out, t_err, pipe_buf = start_pipe_drainers(proc)

        if mode == "clean_stdin_close":
            assert proc.stdin is not None
            payload = ("\n".join(rendered_lines) + "\n").encode("utf-8")
            proc.stdin.write(payload)
            proc.stdin.flush()

        token, conn = barrier.wait_for_barrier(proc, deadline)
        barrier_token = token
        if token is not None:
            # While child transaction is still open at the barrier, verify isolation externally.
            during_observer = observe_table_rows(
                psql_bin, dsn, table, min(cleanup_timeout, 10.0), secrets
            )
            if mode == "clean_stdin_close":
                # Unblock barrier and immediately close stdin without COMMIT -> clean EOF exit.
                barrier.release(conn)
                if proc.stdin is not None:
                    proc.stdin.close()
                try:
                    proc.wait(timeout=min(cleanup_timeout, max(2.0, deadline - time.monotonic())))
                except subprocess.TimeoutExpired:
                    timed_out = True
                    kill_process_group(proc)
                    proc.wait(timeout=5)
            else:
                # Abruptly kill ONLY this dedicated psql subprocess group (never the server).
                kill_process_group(proc)
                try:
                    if conn is not None:
                        conn.close()
                except OSError:
                    pass
                try:
                    proc.wait(timeout=min(cleanup_timeout, 10.0))
                except subprocess.TimeoutExpired:
                    timed_out = True
        else:
            if proc.poll() is None:
                proc.wait(timeout=min(cleanup_timeout, 5.0))

        t_out.join(timeout=5)
        t_err.join(timeout=5)
        stdout_text = sanitize_text(pipe_buf["stdout"].decode("utf-8", errors="replace"), secrets)
        stderr_text = sanitize_text(pipe_buf["stderr"].decode("utf-8", errors="replace"), secrets)
        exit_code = proc.returncode
    except CaseTimeoutError as exc:
        timed_out = True
        if proc is not None and proc.poll() is None:
            kill_process_group(proc)
            try:
                proc.wait(timeout=5)
            except Exception:
                pass
        recorder.record_timeout(f"{side}.{mode}: {exc}")
        stderr_text = str(exc)
        exit_code = proc.returncode if proc is not None else None
    finally:
        barrier.close()

    duration_ms = int((time.monotonic() - start) * 1000)
    after_observer, rollback_observed_ms = poll_observer_for_only_base_row(
        psql_bin, dsn, table, cleanup_timeout, secrets
    )

    stdout_lines = [ln for ln in stdout_text.replace("\r\n", "\n").splitlines() if ln != ""]
    outcome = "collected"
    if timed_out:
        outcome = "timeout"
        recorder.record_timeout(f"{side}.{mode}: psql disconnect flow timed out")

    recorder.check(
        f"{side}.disconnect.{mode}.barrier_confirmed_in_txn",
        barrier_token == "disconnect_in_txn",
        f"expected barrier 'disconnect_in_txn', got {barrier_token!r}; stderr={stderr_text.strip()!r}",
    )
    recorder.check(
        f"{side}.disconnect.{mode}.observer_during_open_txn_only_id1",
        during_observer is not None
        and during_observer["exit_code"] == 0
        and during_observer["rows"] == [["1", "base"]],
        f"expected only (1, 'base') visible externally while txn open, got {during_observer}",
    )

    if mode == "clean_stdin_close":
        if not timed_out and (exit_code is None or exit_code < 0 or exit_code in (1, 2)):
            outcome = "exception"
            recorder.record_exception(
                f"{side}.clean_stdin_close: unexpected exit_code={exit_code}"
            )
        recorder.check(
            f"{side}.disconnect.clean_stdin_close.clean_exit_zero",
            not timed_out and exit_code == 0,
            f"expected clean EOF exit 0, got {exit_code}; stderr={stderr_text.strip()!r}",
        )
        recorder.check(
            f"{side}.disconnect.clean_stdin_close.in_txn_saw_row2",
            "2|uncommitted_disconnect" in stdout_lines
            and "PG19_DISCONNECT_IN_TXN_READY" in stdout_lines,
            f"expected in-txn row 2 & barrier marker in stdout, got {stdout_lines}",
        )
    else:
        recorder.check(
            f"{side}.disconnect.abrupt_termination.killed_by_sigkill",
            not timed_out and exit_code == -signal.SIGKILL,
            f"expected child SIGKILL (-{int(signal.SIGKILL)}), got {exit_code}",
        )

    recorder.check(
        f"{side}.disconnect.{mode}.observer_after_disconnect_only_id1",
        after_observer["exit_code"] == 0
        and after_observer["header"] == "id|v"
        and after_observer["rows"] == [["1", "base"]],
        f"expected only (1, 'base') after {mode} within {cleanup_timeout}s, got {after_observer}",
    )

    record = {
        "run_id": run_id,
        "case_id": case_id,
        "side": side,
        "step": f"disconnect_{mode}",
        "mode": mode,
        "termination_method": termination_method,
        "sql_order": 1 if mode == "clean_stdin_close" else 2,
        "sql_fixture": fixture_path.name,
        "command": redact_argv(argv, secrets),
        "barrier_token": barrier_token,
        "stdout": stdout_text,
        "stdout_lines": stdout_lines,
        "stderr": stderr_text,
        "exit_code": exit_code,
        "signal": -exit_code if isinstance(exit_code, int) and exit_code < 0 else None,
        "timed_out": timed_out,
        "sqlstate": extract_sqlstate(stderr_text),
        "txn_state": "T_then_disconnected",
        "command_tags": extract_command_tags(stdout_lines),
        "observer_checks": {
            "during_open_txn": during_observer,
            "after_disconnect": after_observer,
        },
        "rollback_observed_ms": rollback_observed_ms,
        "wire_fields": "uncollected",
        "duration_ms": duration_ms,
        "outcome": outcome,
    }
    append_jsonl(evidence_dir, side, record)
    return record


def run_case_disconnect(
    config: dict[str, Any],
    psql_bin: Path,
    work_dir: Path,
    evidence_dir: Path,
    secrets: list[str],
    recorder: AssertionRecorder,
    tables_to_clean: list[str],
) -> dict[str, Any]:
    fixture_path = Path(__file__).with_name(CASE_FIXTURES["disconnect"])
    table_clean = make_run_table("disconnect", config["run_id"], "clean")
    table_abrupt = make_run_table("disconnect", config["run_id"], "abrupt")
    tables_to_clean.extend([table_clean, table_abrupt])
    case_id = "pg19_psql_disconnect"

    sub_outcomes: dict[str, dict[str, Any]] = {
        "clean_stdin_close": {},
        "abrupt_termination": {},
    }

    for mode, table in (
        ("clean_stdin_close", table_clean),
        ("abrupt_termination", table_abrupt),
    ):
        ref_rec = execute_disconnect_subphase(
            mode,
            psql_bin,
            config["reference_dsn"],
            "reference",
            table,
            fixture_path,
            work_dir,
            evidence_dir,
            config["run_id"],
            case_id,
            float(config["timeout_seconds"]),
            float(config["cleanup_timeout_seconds"]),
            secrets,
            recorder,
        )
        aster_rec = execute_disconnect_subphase(
            mode,
            psql_bin,
            config["aster_dsn"],
            "aster",
            table,
            fixture_path,
            work_dir,
            evidence_dir,
            config["run_id"],
            case_id,
            float(config["timeout_seconds"]),
            float(config["cleanup_timeout_seconds"]),
            secrets,
            recorder,
        )
        recorder.check(
            f"cross.disconnect.{mode}.observer_rows_match",
            aster_rec["observer_checks"]["after_disconnect"]["rows"]
            == ref_rec["observer_checks"]["after_disconnect"]["rows"]
            == [["1", "base"]],
            f"{mode} observer rows differ between aster and reference",
        )
        sub_outcomes[mode] = {
            "reference_exit_code": ref_rec["exit_code"],
            "aster_exit_code": aster_rec["exit_code"],
            "reference_rows_after": ref_rec["observer_checks"]["after_disconnect"]["rows"],
            "aster_rows_after": aster_rec["observer_checks"]["after_disconnect"]["rows"],
            "reference_rollback_observed_ms": ref_rec["rollback_observed_ms"],
            "aster_rollback_observed_ms": aster_rec["rollback_observed_ms"],
        }

    return {"sub_outcomes": sub_outcomes}


def strip_ansi(text: str) -> str:
    text = ANSI_OSC_RE.sub("", text)
    text = ANSI_CSI_RE.sub("", text)
    return text


def prompt_indicator_to_txn_state(indicator: str) -> str:
    return {"": "I", "*": "T", "!": "E", "?": "?"}.get(indicator, "uncollected")


def load_interactive_statements(fixture_path: Path, table: str) -> list[str]:
    stmts: list[str] = []
    for raw_line in fixture_path.read_text(encoding="utf-8").splitlines():
        stripped = raw_line.strip()
        if not stripped or stripped.startswith("--"):
            continue
        stmts.append(stripped.replace(":pg19_table", table))
    return stmts


def has_ordered_subsequence(lines: list[str], expected: list[str]) -> bool:
    idx = 0
    for line in lines:
        if idx < len(expected) and line == expected[idx]:
            idx += 1
    return idx == len(expected)


def drain_nonblocking_fd(fd: int) -> bytes:
    chunks: list[bytes] = []
    while True:
        ready, _, _ = select.select([fd], [], [], 0.0)
        if not ready:
            break
        try:
            data = os.read(fd, 4096)
        except OSError as exc:
            if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EIO):
                break
            raise
        if not data:
            break
        chunks.append(data)
    return b"".join(chunks)


def read_pty_until_prompt(
    master_fd: int,
    stderr_fd: int,
    proc: subprocess.Popen[bytes],
    deadline: float,
) -> tuple[str, str, str, bool]:
    """Read PTY stdout and separate stderr pipe until PROMPT1 appears (no blind sleep)."""
    pty_chunks: list[bytes] = []
    err_chunks: list[bytes] = []
    pty_eof = False
    err_eof = False

    while time.monotonic() < deadline:
        watch: list[int] = []
        if not pty_eof:
            watch.append(master_fd)
        if not err_eof:
            watch.append(stderr_fd)
        if not watch:
            break
        wait_s = min(0.1, max(0.01, deadline - time.monotonic()))
        readable, _, _ = select.select(watch, [], [], wait_s)

        if stderr_fd in readable:
            try:
                data = os.read(stderr_fd, 4096)
            except OSError as exc:
                if exc.errno == errno.EIO:
                    data = b""
                else:
                    raise
            if not data:
                err_eof = True
            else:
                err_chunks.append(data)

        if master_fd in readable:
            try:
                data = os.read(master_fd, 4096)
            except OSError as exc:
                if exc.errno == errno.EIO:
                    data = b""
                else:
                    raise
            if not data:
                pty_eof = True
            else:
                pty_chunks.append(data)

        decoded = strip_ansi(b"".join(pty_chunks).decode("utf-8", errors="replace")).replace(
            "\r\n", "\n"
        )
        m2 = PROMPT2_RE.search(decoded)
        if m2 is not None:
            raise CaseExecutionException(
                f"psql entered unexpected continuation prompt PROMPT2: {decoded!r}"
            )
        m1 = PROMPT1_RE.search(decoded)
        if m1 is not None:
            # Drain any already-buffered stderr bytes without sleeping.
            if not err_eof:
                err_chunks.append(drain_nonblocking_fd(stderr_fd))
            body = decoded[: m1.start()]
            err_text = b"".join(err_chunks).decode("utf-8", errors="replace")
            return body, err_text, prompt_indicator_to_txn_state(m1.group(1)), False

        if pty_eof and proc.poll() is not None:
            break

    decoded = strip_ansi(b"".join(pty_chunks).decode("utf-8", errors="replace")).replace(
        "\r\n", "\n"
    )
    err_text = b"".join(err_chunks).decode("utf-8", errors="replace")
    if time.monotonic() >= deadline:
        raise CaseTimeoutError(
            f"timed out waiting for psql interactive prompt; partial_out={decoded!r}, stderr={err_text!r}"
        )
    return decoded, err_text, "exited", True


def execute_interactive_side(
    psql_bin: Path,
    dsn: str,
    side: str,
    table: str,
    fixture_path: Path,
    evidence_dir: Path,
    run_id: str,
    case_id: str,
    timeout_seconds: float,
    cleanup_timeout: float,
    secrets: list[str],
    recorder: AssertionRecorder,
) -> dict[str, Any]:
    statements = load_interactive_statements(fixture_path, table)
    argv = [str(psql_bin)] + list(PSQL_BASE_FLAGS) + [
        "-v",
        f"PROMPT1={PROMPT1_VALUE}",
        "-v",
        f"PROMPT2={PROMPT2_VALUE}",
        "-d",
        dsn,
    ]
    start = time.monotonic()
    deadline = start + timeout_seconds

    master_fd, slave_fd = pty.openpty()
    pty_verified = os.isatty(slave_fd)
    # Set wide terminal dimensions so SQL lines never wrap awkwardly.
    try:
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 200, 0, 0))
    except OSError:
        pass

    proc: subprocess.Popen[bytes] | None = None
    step_records: list[dict[str, Any]] = []
    observer_checks: dict[str, dict[str, Any]] = {}
    all_stderr_parts: list[str] = []
    timed_out = False
    unexpected_exit = False
    exit_code: int | None = None
    initial_txn_state = "uncollected"
    dup_error_remained_alive = False
    dup_error_txn_state = "uncollected"
    dup_error_sqlstate = ""
    recovery_txn_state = "uncollected"
    recovery_rows_ok = False

    try:
        proc = subprocess.Popen(
            argv,
            env=build_clean_env(interactive=True),
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=subprocess.PIPE,
            start_new_session=True,
            close_fds=True,
        )
        os.close(slave_fd)
        slave_fd = -1
        assert proc.stderr is not None
        stderr_fd = proc.stderr.fileno()

        banner_out, banner_err, initial_txn_state, exited = read_pty_until_prompt(
            master_fd, stderr_fd, proc, deadline
        )
        banner_out = sanitize_text(banner_out, secrets)
        banner_err = sanitize_text(banner_err, secrets)
        if banner_err:
            all_stderr_parts.append(banner_err)
        if exited:
            unexpected_exit = True
            raise CaseExecutionException(
                f"{side}: psql exited before initial prompt (stderr={banner_err!r})"
            )

        recorder.check(
            f"{side}.interactive.real_pty_attached",
            pty_verified and initial_txn_state == "I",
            f"pty_verified={pty_verified}, initial_txn_state={initial_txn_state!r}",
        )

        # Map exact expected output lines & txn states for each statement in pg19_psql_interactive.sql.
        for idx, stmt in enumerate(statements, start=1):
            step_start = time.monotonic()
            os.write(master_fd, (stmt + "\n").encode("utf-8"))

            if stmt == "\\q":
                remaining = max(1.0, deadline - time.monotonic())
                try:
                    proc.wait(timeout=remaining)
                except subprocess.TimeoutExpired:
                    timed_out = True
                    kill_process_group(proc)
                    proc.wait(timeout=5)
                tail_err = sanitize_text(
                    drain_nonblocking_fd(stderr_fd).decode("utf-8", errors="replace"), secrets
                )
                if tail_err:
                    all_stderr_parts.append(tail_err)
                exit_code = proc.returncode
                step_records.append(
                    {
                        "sql_order": idx,
                        "statement": stmt,
                        "output_lines": [],
                        "stderr": tail_err,
                        "txn_state_after": "closed",
                        "alive_after": False,
                        "duration_ms": int((time.monotonic() - step_start) * 1000),
                    }
                )
                break

            out_chunk, err_chunk, txn_state, exited = read_pty_until_prompt(
                master_fd, stderr_fd, proc, deadline
            )
            # For the intentional duplicate-key error step, ensure stderr pipe bytes
            # emitted right before/after PROMPT1 are captured completely.
            if "(1, 'dup_interactive')" in stmt and "23505" not in err_chunk:
                err_wait_deadline = min(deadline, time.monotonic() + 3.0)
                while "23505" not in err_chunk and time.monotonic() < err_wait_deadline:
                    ready, _, _ = select.select([stderr_fd], [], [], 0.05)
                    if ready:
                        more = os.read(stderr_fd, 4096)
                        if not more:
                            break
                        err_chunk += more.decode("utf-8", errors="replace")

            out_chunk = sanitize_text(out_chunk, secrets)
            err_chunk = sanitize_text(err_chunk, secrets)
            if err_chunk:
                all_stderr_parts.append(err_chunk)

            raw_lines = [ln.strip() for ln in out_chunk.splitlines() if ln.strip()]
            # Remove the echoed input line if the PTY echoed it verbatim.
            output_lines = [ln for ln in raw_lines if ln != stmt]
            alive = proc.poll() is None

            step_rec = {
                "sql_order": idx,
                "statement": stmt,
                "output_lines": output_lines,
                "stderr": err_chunk,
                "sqlstate": extract_sqlstate(err_chunk),
                "txn_state_after": txn_state,
                "alive_after": alive,
                "duration_ms": int((time.monotonic() - step_start) * 1000),
            }
            step_records.append(step_rec)

            if exited:
                unexpected_exit = True
                proc.wait(timeout=5)
                exit_code = proc.returncode
                if "(1, 'dup_interactive')" in stmt:
                    recorder.check(
                        f"{side}.interactive.on_error_stop_stays_at_prompt",
                        False,
                        f"psql exited with {exit_code} on interactive ON_ERROR_STOP error "
                        "(must stay at prompt, not apply non-interactive exit 3)",
                    )
                else:
                    recorder.record_exception(
                        f"{side}: psql interactive exited unexpectedly at step {idx} ({stmt!r}) "
                        f"with code {exit_code}"
                    )
                break

            # Per-step assertions matching normal equivalent flow + interactive recovery.
            if idx == 1:
                recorder.check(
                    f"{side}.interactive.step1_create_table",
                    "CREATE TABLE" in output_lines and txn_state == "I",
                    f"step1={step_rec}",
                )
            elif idx == 2:
                recorder.check(
                    f"{side}.interactive.step2_insert_base_and_null",
                    "INSERT 0 2" in output_lines and txn_state == "I",
                    f"step2={step_rec}",
                )
            elif idx == 3:
                recorder.check(
                    f"{side}.interactive.step3_select_initial",
                    has_ordered_subsequence(
                        output_lines, ["id|v", "1|base", "2|<SQL_NULL>", "(2 rows)"]
                    )
                    and txn_state == "I",
                    f"step3={step_rec}",
                )
            elif idx == 4:
                recorder.check(
                    f"{side}.interactive.step4_begin_update_txn",
                    "BEGIN" in output_lines and txn_state == "T",
                    f"step4={step_rec}",
                )
            elif idx == 5:
                recorder.check(
                    f"{side}.interactive.step5_update_temporary",
                    "UPDATE 1" in output_lines and txn_state == "T",
                    f"step5={step_rec}",
                )
            elif idx == 6:
                recorder.check(
                    f"{side}.interactive.step6_select_in_txn_temporary",
                    has_ordered_subsequence(
                        output_lines, ["id|v", "1|temporary", "2|<SQL_NULL>", "(2 rows)"]
                    )
                    and txn_state == "T",
                    f"step6={step_rec}",
                )
            elif idx == 7:
                recorder.check(
                    f"{side}.interactive.step7_rollback",
                    "ROLLBACK" in output_lines and txn_state == "I",
                    f"step7={step_rec}",
                )
            elif idx == 8:
                recorder.check(
                    f"{side}.interactive.step8_select_after_rollback",
                    has_ordered_subsequence(
                        output_lines, ["id|v", "1|base", "2|<SQL_NULL>", "(2 rows)"]
                    )
                    and txn_state == "I",
                    f"step8={step_rec}",
                )
                obs = observe_table_rows(psql_bin, dsn, table, min(cleanup_timeout, 15.0), secrets)
                observer_checks["after_rollback"] = obs
                recorder.check(
                    f"{side}.interactive.observer_after_rollback",
                    obs["exit_code"] == 0 and obs["rows"] == [["1", "base"], ["2", "<SQL_NULL>"]],
                    f"observer after_rollback={obs}",
                )
            elif idx == 9:
                recorder.check(
                    f"{side}.interactive.step9_begin_commit_txn",
                    "BEGIN" in output_lines and txn_state == "T",
                    f"step9={step_rec}",
                )
            elif idx == 10:
                recorder.check(
                    f"{side}.interactive.step10_insert_committed",
                    "INSERT 0 1" in output_lines and txn_state == "T",
                    f"step10={step_rec}",
                )
            elif idx == 11:
                recorder.check(
                    f"{side}.interactive.step11_commit",
                    "COMMIT" in output_lines and txn_state == "I",
                    f"step11={step_rec}",
                )
            elif idx == 12:
                recorder.check(
                    f"{side}.interactive.step12_select_after_commit",
                    has_ordered_subsequence(
                        output_lines,
                        ["id|v", "1|base", "2|<SQL_NULL>", "3|committed", "(3 rows)"],
                    )
                    and txn_state == "I",
                    f"step12={step_rec}",
                )
                obs = observe_table_rows(psql_bin, dsn, table, min(cleanup_timeout, 15.0), secrets)
                observer_checks["after_commit"] = obs
                recorder.check(
                    f"{side}.interactive.observer_after_commit",
                    obs["exit_code"] == 0
                    and obs["rows"] == [["1", "base"], ["2", "<SQL_NULL>"], ["3", "committed"]],
                    f"observer after_commit={obs}",
                )
            elif idx == 13:
                recorder.check(
                    f"{side}.interactive.step13_begin_error_recovery_txn",
                    "BEGIN" in output_lines and txn_state == "T",
                    f"step13={step_rec}",
                )
            elif idx == 14:
                recorder.check(
                    f"{side}.interactive.step14_insert_aborted_row4",
                    "INSERT 0 1" in output_lines and txn_state == "T",
                    f"step14={step_rec}",
                )
            elif idx == 15:
                dup_error_remained_alive = alive
                dup_error_txn_state = txn_state
                dup_error_sqlstate = extract_sqlstate(err_chunk)
                recorder.check(
                    f"{side}.interactive.step15_on_error_stop_stays_at_prompt",
                    alive and txn_state == "E",
                    f"expected psql to stay alive at failed-txn prompt 'E', got alive={alive}, txn_state={txn_state!r}",
                )
                recorder.check(
                    f"{side}.interactive.step15_duplicate_pk_sqlstate_23505",
                    "23505" in err_chunk and dup_error_sqlstate == "23505",
                    f"expected SQLSTATE 23505 in stderr, got err={err_chunk!r}",
                )
            elif idx == 16:
                recovery_txn_state = txn_state
                recorder.check(
                    f"{side}.interactive.step16_same_session_rollback",
                    alive and "ROLLBACK" in output_lines and txn_state == "I",
                    f"step16={step_rec}",
                )
            elif idx == 17:
                recovery_rows_ok = (
                    has_ordered_subsequence(
                        output_lines,
                        ["id|v", "1|base", "2|<SQL_NULL>", "3|committed", "(3 rows)"],
                    )
                    and not any("aborted_interactive" in ln for ln in output_lines)
                    and txn_state == "I"
                )
                recorder.check(
                    f"{side}.interactive.step17_same_session_recovery_select",
                    recovery_rows_ok,
                    f"step17={step_rec}",
                )
                obs = observe_table_rows(psql_bin, dsn, table, min(cleanup_timeout, 15.0), secrets)
                observer_checks["after_interactive_recovery"] = obs
                recorder.check(
                    f"{side}.interactive.observer_after_recovery",
                    obs["exit_code"] == 0
                    and obs["rows"] == [["1", "base"], ["2", "<SQL_NULL>"], ["3", "committed"]],
                    f"observer after_interactive_recovery={obs}",
                )
            elif idx == 18:
                recorder.check(
                    f"{side}.interactive.step18_drop_table",
                    "DROP TABLE" in output_lines and txn_state == "I",
                    f"step18={step_rec}",
                )
    except CaseTimeoutError as exc:
        timed_out = True
        recorder.record_timeout(f"{side}.interactive: {exc}")
        if proc is not None and proc.poll() is None:
            kill_process_group(proc)
            try:
                proc.wait(timeout=5)
            except Exception:
                pass
        exit_code = proc.returncode if proc is not None else None
    except CaseExecutionException as exc:
        recorder.record_exception(f"{side}.interactive: {exc}")
        if proc is not None and proc.poll() is None:
            kill_process_group(proc)
            try:
                proc.wait(timeout=5)
            except Exception:
                pass
        exit_code = proc.returncode if proc is not None else None
    finally:
        if slave_fd >= 0:
            try:
                os.close(slave_fd)
            except OSError:
                pass
        try:
            os.close(master_fd)
        except OSError:
            pass
        if proc is not None and proc.stderr is not None:
            try:
                proc.stderr.close()
            except OSError:
                pass

    duration_ms = int((time.monotonic() - start) * 1000)
    post_drop_absent = verify_table_absent(
        psql_bin, dsn, table, min(cleanup_timeout, 15.0), secrets
    )
    recorder.check(
        f"{side}.interactive.exit_code_zero_after_quit",
        not timed_out and not unexpected_exit and exit_code == 0,
        f"expected interactive exit 0 after \\q, got exit_code={exit_code}",
    )
    recorder.check(
        f"{side}.interactive.table_dropped_after_session",
        post_drop_absent["absent"],
        f"post-drop table absence check={post_drop_absent}",
    )

    record = {
        "run_id": run_id,
        "case_id": case_id,
        "side": side,
        "step": "interactive_pty_session",
        "sql_order": 1,
        "sql_fixture": fixture_path.name,
        "pty_attached": pty_verified,
        "command": redact_argv(argv, secrets),
        "steps": step_records,
        "stderr": "".join(all_stderr_parts),
        "exit_code": exit_code,
        "signal": -exit_code if isinstance(exit_code, int) and exit_code < 0 else None,
        "timed_out": timed_out,
        "sqlstate": dup_error_sqlstate,
        "txn_state_transitions": [s["txn_state_after"] for s in step_records],
        "dup_error_remained_alive": dup_error_remained_alive,
        "dup_error_txn_state": dup_error_txn_state,
        "recovery_txn_state": recovery_txn_state,
        "recovery_rows_ok": recovery_rows_ok,
        "observer_checks": observer_checks,
        "post_drop_absent": post_drop_absent,
        "wire_fields": "uncollected",
        "duration_ms": duration_ms,
        "outcome": "timeout" if timed_out else ("exception" if unexpected_exit else "collected"),
    }
    append_jsonl(evidence_dir, side, record)
    return record


def run_case_interactive(
    config: dict[str, Any],
    psql_bin: Path,
    evidence_dir: Path,
    secrets: list[str],
    recorder: AssertionRecorder,
    tables_to_clean: list[str],
) -> dict[str, Any]:
    fixture_path = Path(__file__).with_name(CASE_FIXTURES["interactive"])
    table = make_run_table("interactive", config["run_id"])
    tables_to_clean.append(table)
    case_id = "pg19_psql_interactive"

    ref_rec = execute_interactive_side(
        psql_bin,
        config["reference_dsn"],
        "reference",
        table,
        fixture_path,
        evidence_dir,
        config["run_id"],
        case_id,
        float(config["timeout_seconds"]),
        float(config["cleanup_timeout_seconds"]),
        secrets,
        recorder,
    )
    aster_rec = execute_interactive_side(
        psql_bin,
        config["aster_dsn"],
        "aster",
        table,
        fixture_path,
        evidence_dir,
        config["run_id"],
        case_id,
        float(config["timeout_seconds"]),
        float(config["cleanup_timeout_seconds"]),
        secrets,
        recorder,
    )

    recorder.check(
        "cross.interactive.txn_state_transitions_match",
        aster_rec["txn_state_transitions"] == ref_rec["txn_state_transitions"],
        f"aster={aster_rec['txn_state_transitions']}, ref={ref_rec['txn_state_transitions']}",
    )
    recorder.check(
        "cross.interactive.both_stayed_at_prompt_on_23505",
        aster_rec["dup_error_remained_alive"]
        and ref_rec["dup_error_remained_alive"]
        and aster_rec["sqlstate"] == "23505"
        and ref_rec["sqlstate"] == "23505",
        "interactive ON_ERROR_STOP behavior or SQLSTATE 23505 mismatch",
    )
    recorder.check(
        "cross.interactive.observer_after_recovery_match",
        aster_rec["observer_checks"].get("after_interactive_recovery", {}).get("rows")
        == ref_rec["observer_checks"].get("after_interactive_recovery", {}).get("rows")
        == [["1", "base"], ["2", "<SQL_NULL>"], ["3", "committed"]],
        "observer after interactive recovery differs between aster and reference",
    )
    return {"reference": ref_rec, "aster": aster_rec}


def cleanup_resources(
    psql_bin: Path | None,
    config: dict[str, Any] | None,
    tables_to_clean: list[str],
    work_dir: Path | None,
    secrets: list[str],
) -> dict[str, Any]:
    """Independent admin DROP TABLE IF EXISTS + table absence + temp file cleanup."""
    cleanup_errors: list[str] = []
    per_side: dict[str, list[dict[str, Any]]] = {"reference": [], "aster": []}
    cleanup_timeout = float(config["cleanup_timeout_seconds"]) if config else 15.0

    if psql_bin is not None and config is not None and tables_to_clean:
        for side, dsn_key in (("reference", "reference_dsn"), ("aster", "aster_dsn")):
            dsn = config.get(dsn_key)
            if not dsn:
                continue
            for table in tables_to_clean:
                drop_sql = f"DROP TABLE IF EXISTS {table};"
                drop_res = run_simple_psql(
                    psql_bin, dsn, drop_sql, min(cleanup_timeout, 15.0), PSQL_BASE_FLAGS
                )
                absent_res = verify_table_absent(
                    psql_bin, dsn, table, min(cleanup_timeout, 15.0), secrets
                )
                entry = {
                    "table": table,
                    "drop_sql": drop_sql,
                    "drop_exit_code": drop_res["exit_code"],
                    "drop_timed_out": drop_res["timed_out"],
                    "drop_stdout": sanitize_text(drop_res["stdout"], secrets),
                    "drop_stderr": sanitize_text(drop_res["stderr"], secrets),
                    "verified_absent": absent_res["absent"],
                    "absence_check": absent_res,
                }
                per_side[side].append(entry)
                if drop_res["timed_out"] or drop_res["exit_code"] != 0:
                    cleanup_errors.append(
                        f"{side} DROP TABLE IF EXISTS {table} failed "
                        f"(exit={drop_res['exit_code']}, timed_out={drop_res['timed_out']})"
                    )
                if not absent_res["absent"]:
                    cleanup_errors.append(
                        f"{side} table {table} still present after cleanup drop"
                    )

    temp_dir_removed = True
    if work_dir is not None and work_dir.exists():
        try:
            shutil.rmtree(work_dir)
        except Exception as exc:
            cleanup_errors.append(f"failed to remove temp dir {work_dir}: {exc}")
        temp_dir_removed = not work_dir.exists()
        if not temp_dir_removed:
            cleanup_errors.append(f"temp dir still exists after removal: {work_dir}")

    return {
        "tables_cleaned": list(tables_to_clean),
        "endpoints": per_side,
        "temp_dir_removed": temp_dir_removed,
        "cleanup_errors": cleanup_errors,
        "cleanup_ok": len(cleanup_errors) == 0,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="PG19 real psql workflow driver")
    parser.add_argument(
        "--case",
        required=True,
        choices=sorted(CASE_FIXTURES.keys()),
        help="psql workflow case to execute",
    )
    args = parser.parse_args(argv)
    case_slug: str = args.case
    case_id = f"pg19_psql_{case_slug}"

    config: dict[str, Any] | None = None
    psql_bin: Path | None = None
    evidence_dir: Path | None = None
    work_dir: Path | None = None
    secrets: list[str] = []
    tables_to_clean: list[str] = []
    recorder = AssertionRecorder()
    executed = 0
    primary_error: str | None = None
    case_extra: dict[str, Any] = {}

    try:
        config = load_config()
        secrets = [config["reference_dsn"], config["aster_dsn"]]
        evidence_dir = Path(config["evidence_dir"])
        evidence_dir.mkdir(parents=True, exist_ok=True)
        work_dir = Path(tempfile.mkdtemp(prefix=f"pg19_psql_{case_slug}_"))
        os.chmod(work_dir, 0o700)

        psql_bin = resolve_psql_binary(config)
        client_meta = collect_psql_metadata(psql_bin)
        ref_probe = probe_endpoint(
            psql_bin,
            config["reference_dsn"],
            "reference",
            float(config["timeout_seconds"]),
            secrets,
        )
        aster_probe = probe_endpoint(
            psql_bin,
            config["aster_dsn"],
            "aster",
            float(config["timeout_seconds"]),
            secrets,
        )

        fixture_path = Path(__file__).with_name(CASE_FIXTURES[case_slug])
        if not fixture_path.is_file():
            raise PreparationError(f"missing SQL fixture file: {fixture_path}")

        env_doc = {
            "case_id": case_id,
            "case_slug": case_slug,
            "run_id": config["run_id"],
            "backend": config.get("backend", "uncollected"),
            "storage": config.get("storage", "uncollected"),
            "authentication": config.get("authentication", "uncollected"),
            "timeout_seconds": config["timeout_seconds"],
            "cleanup_timeout_seconds": config["cleanup_timeout_seconds"],
            "os": {"platform": platform.platform(), "sys_platform": sys.platform},
            "client": client_meta,
            "fixture": {
                "name": fixture_path.name,
                "path": str(fixture_path),
                "sha256": sha256_file(fixture_path),
            },
            "endpoints": {
                "reference": ref_probe,
                "aster": aster_probe,
            },
        }
        write_json_atomic(evidence_dir / "environment.json", env_doc)

        executed = 1
        if case_slug == "normal":
            case_extra = run_case_normal(
                config, psql_bin, work_dir, evidence_dir, secrets, recorder, tables_to_clean
            )
        elif case_slug == "error_exit":
            case_extra = run_case_error_exit(
                config, psql_bin, work_dir, evidence_dir, secrets, recorder, tables_to_clean
            )
        elif case_slug == "disconnect":
            case_extra = run_case_disconnect(
                config, psql_bin, work_dir, evidence_dir, secrets, recorder, tables_to_clean
            )
        elif case_slug == "interactive":
            case_extra = run_case_interactive(
                config, psql_bin, evidence_dir, secrets, recorder, tables_to_clean
            )
        else:
            raise PreparationError(f"unsupported case: {case_slug}")

        if recorder.timeouts:
            primary_error = "; ".join(recorder.timeouts)
        elif recorder.exceptions:
            primary_error = "; ".join(recorder.exceptions)
        elif recorder.failed_messages:
            primary_error = "; ".join(recorder.failed_messages)
    except PreparationError as exc:
        primary_error = sanitize_text(f"preparation_error: {exc}", secrets)
        recorder.record_exception(primary_error)
    except CaseTimeoutError as exc:
        primary_error = sanitize_text(f"timeout_error: {exc}", secrets)
        recorder.record_timeout(primary_error)
    except Exception as exc:
        primary_error = sanitize_text(f"unhandled_exception: {type(exc).__name__}: {exc}", secrets)
        recorder.record_exception(primary_error)
    finally:
        cleanup_doc = cleanup_resources(psql_bin, config, tables_to_clean, work_dir, secrets)
        cleanup_error = (
            "; ".join(cleanup_doc["cleanup_errors"]) if cleanup_doc["cleanup_errors"] else None
        )
        cleanup_doc["primary_error"] = primary_error
        cleanup_doc["cleanup_error"] = cleanup_error

        cleanup_ok = bool(cleanup_doc["cleanup_ok"])
        failed_count = recorder.failure_count
        exception_count = len(recorder.exceptions)
        timeout_count = len(recorder.timeouts)
        assertions_count = recorder.assertion_count
        all_passed = (
            primary_error is None
            and cleanup_ok
            and executed == 1
            and assertions_count > 0
            and failed_count == 0
            and exception_count == 0
            and timeout_count == 0
        )

        summary_doc: dict[str, Any] = {
            "case_id": case_id,
            "case_slug": case_slug,
            "run_id": config["run_id"] if config else "uncollected",
            "backend": config.get("backend", "uncollected") if config else "uncollected",
            "passed": all_passed,
            "cleanup_ok": cleanup_ok,
            "discovered": 1,
            "executed": executed,
            "effective": 1 if all_passed else 0,
            "failed": failed_count,
            "exceptions": exception_count,
            "timeouts": timeout_count,
            "skipped": 0,
            "assertions": assertions_count,
            "primary_error": primary_error,
            "cleanup_error": cleanup_error,
            "tables": tables_to_clean,
            "assertion_details": recorder.items,
            "evidence_files": [
                "environment.json",
                "aster.jsonl",
                "reference.jsonl",
                "cleanup.json",
                "summary.json",
            ],
        }
        if "sub_outcomes" in case_extra:
            summary_doc["sub_outcomes"] = case_extra["sub_outcomes"]

        if evidence_dir is not None:
            write_json_atomic(evidence_dir / "cleanup.json", cleanup_doc)
            write_json_atomic(evidence_dir / "summary.json", summary_doc)

    if primary_error is not None:
        sys.stderr.write(f"[{case_id}] PRIMARY_ERROR: {primary_error}\n")
        if cleanup_error is not None:
            sys.stderr.write(f"[{case_id}] CLEANUP_ERROR: {cleanup_error}\n")
        return 1
    if cleanup_error is not None:
        sys.stderr.write(f"[{case_id}] CLEANUP_ERROR: {cleanup_error}\n")
        return 1
    if not all_passed:
        sys.stderr.write(f"[{case_id}] FAILED: assertions={assertions_count}\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
