# Copyright 2026 AsterSQL.
"""Real external libpq 18 end-to-end differential harness for PG19 Tasks 1–7.

Drives the real system libpq shared library via ctypes.CDLL against BOTH a real
PostgreSQL 18.6 reference server (reference_dsn) and AsterSQL (aster_dsn) for
the single requested case slug:
  - insert_read      (Task 1: parameterized INSERT + hit/miss/empty readback)
  - null_metadata    (Task 2: SQL NULL vs '' vs 'NULL', zero-row & binary metadata)
  - update_delete    (Task 3: parameterized UPDATE/DELETE + zero-row no-op checks)
  - commit           (Task 4: BEGIN -> I->T -> INSERT -> read -> COMMIT -> T->I -> read)
  - rollback         (Task 5: BEGIN -> UPDATE -> in-txn read -> ROLLBACK -> I -> restored)
  - error_recovery   (Task 6: PK 23505 -> INERROR -> 25P02 -> ROLLBACK -> IDLE + bound query)
  - protocol_formats (Task 7: continuous lifecycle across default/3.0/3.2 + 4 text/binary dirs)

Fails closed on missing PG19_CONFIG, missing/incompatible libpq (< 180000), missing
required symbols, missing or non-18.6 reference PostgreSQL, assertion mismatches,
protocol 3.2 fallback, resource leaks (PGresult/PGconn), or cleanup failures.
Never prints raw DSNs, passwords, or raw PG19_CONFIG contents.
"""
from __future__ import annotations

import argparse
import ctypes as c
import ctypes.util
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import signal
import struct
import sys
import time
import traceback
from typing import Any
from urllib.parse import urlsplit

sys.dont_write_bytecode = True

CASES: tuple[str, ...] = (
    "insert_read",
    "null_metadata",
    "update_delete",
    "commit",
    "rollback",
    "error_recovery",
    "protocol_formats",
)

CONNECTION_OK = 0
CONNECTION_BAD = 1

PGRES_EMPTY_QUERY = 0
PGRES_COMMAND_OK = 1
PGRES_TUPLES_OK = 2
PGRES_FATAL_ERROR = 7

PQTRANS_IDLE = 0
PQTRANS_ACTIVE = 1
PQTRANS_INTRANS = 2
PQTRANS_INERROR = 3
PQTRANS_UNKNOWN = 4

TX_CODE_MAP: dict[int, str] = {
    PQTRANS_IDLE: "I",
    PQTRANS_ACTIVE: "A",
    PQTRANS_INTRANS: "T",
    PQTRANS_INERROR: "E",
    PQTRANS_UNKNOWN: "?",
}

INT4_OID = 23
TEXT_OID = 25

PG_DIAG_FIELDS = (
    ("S", "severity"),
    ("V", "severity_nonlocalized"),
    ("C", "sqlstate"),
    ("M", "message"),
    ("D", "detail"),
    ("H", "hint"),
    ("P", "position"),
    ("s", "schema"),
    ("t", "table"),
    ("c", "column"),
    ("n", "constraint"),
)

_SENSITIVE_KEY_TOKENS = (
    "password",
    "passwd",
    "secret",
    "token",
    "dsn",
    "credential",
    "auth_data",
    "scram",
)

_REQUIRED_LIBPQ_SYMBOLS: tuple[str, ...] = (
    "PQlibVersion",
    "PQconnectdb",
    "PQconnectdbParams",
    "PQstatus",
    "PQfinish",
    "PQexec",
    "PQexecParams",
    "PQprepare",
    "PQdescribePrepared",
    "PQexecPrepared",
    "PQresultStatus",
    "PQresultErrorField",
    "PQresultErrorMessage",
    "PQerrorMessage",
    "PQntuples",
    "PQnfields",
    "PQnparams",
    "PQparamtype",
    "PQfname",
    "PQftype",
    "PQfsize",
    "PQfmod",
    "PQfformat",
    "PQftable",
    "PQftablecol",
    "PQgetvalue",
    "PQgetlength",
    "PQgetisnull",
    "PQclear",
    "PQserverVersion",
    "PQprotocolVersion",
    "PQfullProtocolVersion",
    "PQtransactionStatus",
    "PQparameterStatus",
    "PQbackendPID",
    "PQdb",
    "PQuser",
    "PQcmdStatus",
    "PQcmdTuples",
)


class SignalAbortError(RuntimeError):
    """Raised when SIGTERM or SIGINT interrupts the run so finally cleanup runs."""

    def __init__(self, signum: int) -> None:
        super().__init__(f"interrupted by signal {signum}")
        self.signum = signum


class AssertionFailedError(AssertionError):
    """Structured case assertion failure."""


def _to_bytes(val: str | bytes) -> bytes:
    return val if isinstance(val, bytes) else val.encode("utf-8")


def _decode_cstr(raw: bytes | None) -> str:
    if not raw:
        return ""
    return raw.decode("utf-8", errors="replace")


def redact_dsn(dsn: str) -> str:
    trimmed = dsn.strip()
    if trimmed.startswith(("postgres://", "postgresql://")):
        parts = urlsplit(trimmed)
        if "@" in parts.netloc:
            _, hostpart = parts.netloc.rsplit("@", 1)
            query = f"?{parts.query}" if parts.query else ""
            return f"{parts.scheme}://<redacted>@{hostpart}{parts.path}{query}"
        return trimmed
    tokens: list[str] = []
    for token in trimmed.split():
        if "=" in token:
            key, _ = token.split("=", 1)
            low = key.lower()
            if any(tok in low for tok in ("pass", "secret", "token")):
                tokens.append(f"{key}=<redacted>")
                continue
        tokens.append(token)
    return " ".join(tokens)


def extract_secrets_from_dsn(dsn: str) -> set[str]:
    secrets: set[str] = set()
    trimmed = dsn.strip()
    if not trimmed:
        return secrets
    secrets.add(trimmed)
    if trimmed.startswith(("postgres://", "postgresql://")):
        parts = urlsplit(trimmed)
        if parts.password:
            secrets.add(parts.password)
        if parts.username and parts.password:
            secrets.add(f"{parts.username}:{parts.password}")
    else:
        for token in trimmed.split():
            if "=" in token:
                key, val = token.split("=", 1)
                low = key.lower()
                if any(tok in low for tok in ("pass", "secret", "token")):
                    cleaned = val.strip("'\"")
                    if cleaned:
                        secrets.add(cleaned)
    return secrets


def redact_string(text: str, secrets: tuple[str, ...]) -> str:
    out = text
    for secret in secrets:
        if secret and secret in out:
            out = out.replace(secret, "<redacted>")
    return out


def sanitize_value(value: Any, secrets: tuple[str, ...]) -> Any:
    if isinstance(value, dict):
        cleaned: dict[str, Any] = {}
        for k, v in value.items():
            k_str = str(k)
            k_low = k_str.lower()
            if any(tok in k_low for tok in _SENSITIVE_KEY_TOKENS):
                if isinstance(v, str) and k_low.endswith("dsn"):
                    cleaned[k_str] = redact_dsn(v)
                else:
                    cleaned[k_str] = "<redacted>"
            else:
                cleaned[k_str] = sanitize_value(v, secrets)
        return cleaned
    if isinstance(value, (list, tuple)):
        return [sanitize_value(item, secrets) for item in value]
    if isinstance(value, str):
        return redact_string(value, secrets)
    return value


def sha256_file(path: Path) -> str | None:
    try:
        h = hashlib.sha256()
        with path.open("rb") as f:
            while True:
                chunk = f.read(65536)
                if not chunk:
                    break
                h.update(chunk)
        return h.hexdigest()
    except OSError:
        return None


def make_run_table_name(case_slug: str, run_id: str) -> str:
    """Construct a safe, unique, qualified table name <= 63 chars for the relation."""
    safe_case = re.sub(r"[^a-z0-9_]", "_", case_slug.lower())
    safe_run = re.sub(r"[^a-z0-9_]", "_", run_id.lower())
    rel = f"pg19_l_{safe_case}_{safe_run}"
    if len(rel) > 63:
        digest = hashlib.sha256(run_id.encode("utf-8")).hexdigest()[:8]
        prefix = f"pg19_l_{safe_case}_"
        keep = max(4, 63 - len(prefix) - 1 - len(digest))
        rel = f"{prefix}{safe_run[:keep]}_{digest}"
    assert len(rel) <= 63 and re.fullmatch(r"[a-z][a-z0-9_]*", rel), f"unsafe relation name: {rel}"
    return f"public.{rel}"


def load_pg19_config() -> tuple[dict[str, Any], tuple[str, ...]]:
    raw_path = os.environ.get("PG19_CONFIG", "").strip()
    if not raw_path:
        raise RuntimeError("PG19_CONFIG environment variable is required (no fallback)")
    cfg_path = Path(raw_path)
    if not cfg_path.is_absolute():
        raise RuntimeError("PG19_CONFIG must be an absolute path")
    if not cfg_path.is_file():
        raise RuntimeError(f"PG19_CONFIG file does not exist: {cfg_path}")
    try:
        data = json.loads(cfg_path.read_text(encoding="utf-8"))
    except Exception as err:
        raise RuntimeError(f"failed to parse PG19_CONFIG JSON: {type(err).__name__}") from None
    if not isinstance(data, dict):
        raise RuntimeError("PG19_CONFIG root must be a JSON object")

    for req_key in ("reference_dsn", "aster_dsn", "evidence_dir", "run_id"):
        val = data.get(req_key)
        if not isinstance(val, str) or not val.strip():
            raise RuntimeError(f"PG19_CONFIG missing required non-empty string field '{req_key}'")

    run_id = data["run_id"].strip()
    if not re.fullmatch(r"[A-Za-z0-9_-]{1,64}", run_id):
        raise RuntimeError(f"PG19_CONFIG field 'run_id' contains unsafe characters: {run_id!r}")

    ev_dir = Path(data["evidence_dir"].strip())
    if not ev_dir.is_absolute():
        raise RuntimeError("PG19_CONFIG field 'evidence_dir' must be an absolute path")

    secrets: set[str] = set()
    secrets.update(extract_secrets_from_dsn(data["reference_dsn"]))
    secrets.update(extract_secrets_from_dsn(data["aster_dsn"]))
    # Sort longest first so full DSNs are redacted before partial tokens.
    secret_tuple = tuple(sorted(secrets, key=len, reverse=True))
    return data, secret_tuple


def resolve_libpq_path(config: dict[str, Any]) -> Path:
    candidates: list[tuple[str, str]] = []
    client_path = config.get("client_path")
    if isinstance(client_path, str) and client_path.strip():
        p = Path(client_path.strip())
        if not p.is_file():
            raise RuntimeError(f"configured client_path libpq library not found: {p}")
        return p.resolve()

    env_lib = os.environ.get("PG_LIBPQ_LIBRARY", "").strip()
    if env_lib:
        p = Path(env_lib)
        if not p.is_file():
            raise RuntimeError(f"PG_LIBPQ_LIBRARY file not found: {p}")
        return p.resolve()

    if sys.platform == "darwin":
        candidates.extend(
            [
                ("homebrew_arm64", "/opt/homebrew/opt/libpq/lib/libpq.dylib"),
                ("homebrew_x86_64", "/usr/local/opt/libpq/lib/libpq.dylib"),
            ]
        )
    else:
        candidates.extend(
            [
                ("usr_lib_x86_64", "/usr/lib/x86_64-linux-gnu/libpq.so.5"),
                ("usr_lib_aarch64", "/usr/lib/aarch64-linux-gnu/libpq.so.5"),
                ("usr_lib64", "/usr/lib64/libpq.so.5"),
                ("pgdg_18", "/usr/lib/postgresql/18/lib/libpq.so.5"),
            ]
        )
    for _, cand in candidates:
        p = Path(cand)
        if p.is_file():
            return p.resolve()

    found = ctypes.util.find_library("pq")
    if found:
        p = Path(found)
        if p.is_file():
            return p.resolve()
        # On Linux find_library may return a soname (e.g. 'libpq.so.5'); locate via ldconfig or /proc/self/maps after CDLL.
        return p

    raise RuntimeError(
        "real libpq 18 shared library not found; set PG19_CONFIG.client_path or PG_LIBPQ_LIBRARY (no skip)"
    )


def _locate_loaded_library_path(initial: Path) -> Path:
    if initial.is_file():
        return initial.resolve()
    maps_path = Path("/proc/self/maps")
    if maps_path.is_file():
        try:
            needle = initial.name
            for line in maps_path.read_text(encoding="utf-8", errors="replace").splitlines():
                if needle in line and "/" in line:
                    candidate = Path(line.split()[-1])
                    if candidate.is_file():
                        return candidate.resolve()
        except OSError:
            pass
    return initial


class LibpqBinding:
    """Strict, fail-closed ctypes wrapper around real system libpq >= 18.0 with handle accounting."""

    def __init__(self, library_path: Path) -> None:
        try:
            self._lib = c.CDLL(str(library_path))
        except OSError as err:
            raise RuntimeError(f"failed to load libpq CDLL from {library_path}: {err}") from err

        self.library_path = _locate_loaded_library_path(library_path)
        self.library_sha256 = sha256_file(self.library_path)

        missing = [sym for sym in _REQUIRED_LIBPQ_SYMBOLS if not hasattr(self._lib, sym)]
        if missing:
            raise RuntimeError(
                f"libpq at {self.library_path} is missing required symbols: {', '.join(missing)}"
            )

        p = c.c_void_p
        s = c.c_char_p
        i = c.c_int
        u = c.c_uint

        def bind(name: str, restype: Any, *argtypes: Any) -> Any:
            fn = getattr(self._lib, name)
            fn.restype = restype
            fn.argtypes = argtypes
            setattr(self, name, fn)
            return fn

        bind("PQlibVersion", i)
        bind("PQconnectdb", p, s)
        bind("PQconnectdbParams", p, c.POINTER(s), c.POINTER(s), i)
        bind("PQstatus", i, p)
        bind("PQfinish", None, p)
        bind("PQexec", p, p, s)
        bind(
            "PQexecParams",
            p,
            p,
            s,
            i,
            c.POINTER(u),
            c.POINTER(p),
            c.POINTER(i),
            c.POINTER(i),
            i,
        )
        bind("PQprepare", p, p, s, s, i, c.POINTER(u))
        bind("PQdescribePrepared", p, p, s)
        bind(
            "PQexecPrepared",
            p,
            p,
            s,
            i,
            c.POINTER(p),
            c.POINTER(i),
            c.POINTER(i),
            i,
        )
        bind("PQresultStatus", i, p)
        bind("PQresultErrorField", s, p, i)
        bind("PQresultErrorMessage", s, p)
        bind("PQerrorMessage", s, p)
        bind("PQntuples", i, p)
        bind("PQnfields", i, p)
        bind("PQnparams", i, p)
        bind("PQparamtype", u, p, i)
        bind("PQfname", s, p, i)
        bind("PQftype", u, p, i)
        bind("PQfsize", i, p, i)
        bind("PQfmod", i, p, i)
        bind("PQfformat", i, p, i)
        bind("PQftable", u, p, i)
        bind("PQftablecol", i, p, i)
        bind("PQgetvalue", p, p, i, i)
        bind("PQgetlength", i, p, i, i)
        bind("PQgetisnull", i, p, i, i)
        bind("PQclear", None, p)
        bind("PQserverVersion", i, p)
        bind("PQprotocolVersion", i, p)
        bind("PQfullProtocolVersion", i, p)
        bind("PQtransactionStatus", i, p)
        bind("PQparameterStatus", s, p, s)
        bind("PQbackendPID", i, p)
        bind("PQdb", s, p)
        bind("PQuser", s, p)
        bind("PQcmdStatus", s, p)
        bind("PQcmdTuples", s, p)

        self.lib_version = int(self.PQlibVersion())
        if self.lib_version < 180000:
            raise RuntimeError(
                f"libpq >= 18.0 (180000) is required, found PQlibVersion={self.lib_version} at {self.library_path}"
            )

        self.conns_opened = 0
        self.conns_finished = 0
        self.results_allocated = 0
        self.results_cleared = 0
        self._live_conns: set[int] = set()

    def connect(
        self,
        dsn: str,
        extra_params: dict[str, str] | None = None,
    ) -> Any:
        keywords: list[bytes] = [b"dbname"]
        values: list[bytes] = [_to_bytes(dsn)]
        if extra_params:
            for k, v in extra_params.items():
                keywords.append(_to_bytes(str(k)))
                values.append(_to_bytes(str(v)))
        n = len(keywords)
        k_arr = (c.c_char_p * (n + 1))(*keywords, None)
        v_arr = (c.c_char_p * (n + 1))(*values, None)
        conn = self.PQconnectdbParams(k_arr, v_arr, 1)
        if not conn:
            raise RuntimeError("PQconnectdbParams returned NULL (out of memory)")
        self.conns_opened += 1
        self._live_conns.add(int(conn))
        return conn

    def finish(self, conn: Any) -> None:
        if not conn:
            return
        cid = int(conn)
        if cid in self._live_conns:
            self._live_conns.remove(cid)
            self.PQfinish(conn)
            self.conns_finished += 1

    def status(self, conn: Any) -> int:
        return int(self.PQstatus(conn))

    def is_alive(self, conn: Any) -> bool:
        return bool(conn) and int(conn) in self._live_conns and self.status(conn) == CONNECTION_OK

    def error_message(self, conn: Any) -> str:
        return _decode_cstr(self.PQerrorMessage(conn))

    def tx_status_code(self, conn: Any) -> int:
        return int(self.PQtransactionStatus(conn))

    def tx_status(self, conn: Any) -> str:
        return TX_CODE_MAP.get(self.tx_status_code(conn), "?")

    def protocol_version(self, conn: Any) -> int:
        return int(self.PQprotocolVersion(conn))

    def full_protocol_version(self, conn: Any) -> int:
        return int(self.PQfullProtocolVersion(conn))

    def server_version_num(self, conn: Any) -> int:
        return int(self.PQserverVersion(conn))

    def parameter_status(self, conn: Any, name: str) -> str | None:
        raw = self.PQparameterStatus(conn, _to_bytes(name))
        if raw is None:
            return None
        return raw.decode("utf-8", errors="replace")

    def backend_pid(self, conn: Any) -> int:
        return int(self.PQbackendPID(conn))

    def db(self, conn: Any) -> str:
        return _decode_cstr(self.PQdb(conn))

    def user(self, conn: Any) -> str:
        return _decode_cstr(self.PQuser(conn))

    def _pack_params(
        self,
        param_values: list[str | bytes | bytearray | None] | None,
        param_formats: list[int] | None,
    ) -> tuple[int, Any, Any, Any, list[Any], list[dict[str, Any]]]:
        if not param_values:
            return 0, None, None, None, [], []
        n = len(param_values)
        keepalive: list[Any] = []
        val_ptrs = (c.c_void_p * n)()
        lengths: list[int] = []
        fmts = [0] * n if param_formats is None else [int(x) for x in param_formats]
        if len(fmts) != n:
            raise ValueError(f"param_formats length {len(fmts)} != param_values length {n}")
        param_meta: list[dict[str, Any]] = []

        for idx, val in enumerate(param_values):
            fmt = fmts[idx]
            if val is None:
                val_ptrs[idx] = None
                lengths.append(0)
                param_meta.append({"is_null": True, "format": fmt, "length": 0, "hex": None})
            else:
                raw = val.encode("utf-8") if isinstance(val, str) else bytes(val)
                buf = c.create_string_buffer(raw, len(raw) + 1)
                keepalive.append(buf)
                val_ptrs[idx] = c.addressof(buf)
                lengths.append(len(raw))
                param_meta.append(
                    {
                        "is_null": False,
                        "format": fmt,
                        "length": len(raw),
                        "hex": raw.hex(),
                        "text": raw.decode("utf-8", errors="replace") if fmt == 0 else None,
                    }
                )

        len_arr = (c.c_int * n)(*lengths)
        fmt_arr = (c.c_int * n)(*fmts)
        return n, val_ptrs, len_arr, fmt_arr, keepalive, param_meta

    def exec_simple_observe(self, conn: Any, sql: str) -> dict[str, Any]:
        res = self.PQexec(conn, _to_bytes(sql))
        if not res:
            raise RuntimeError(
                f"PQexec returned NULL for SQL {sql!r}: {self.error_message(conn)}"
            )
        self.results_allocated += 1
        return self._observe_and_clear(conn, res, phase="PQexec")

    def exec_params_observe(
        self,
        conn: Any,
        sql: str,
        param_types: list[int] | None = None,
        param_values: list[str | bytes | bytearray | None] | None = None,
        param_formats: list[int] | None = None,
        result_format: int = 0,
    ) -> tuple[dict[str, Any], list[dict[str, Any]]]:
        n, val_ptrs, len_arr, fmt_arr, keepalive, param_meta = self._pack_params(
            param_values, param_formats
        )
        type_arr = None
        if param_types is not None:
            if len(param_types) != n:
                raise ValueError(f"param_types length {len(param_types)} != param_values length {n}")
            if n > 0:
                type_arr = (c.c_uint * n)(*[int(t) for t in param_types])
        try:
            res = self.PQexecParams(
                conn,
                _to_bytes(sql),
                n,
                type_arr,
                val_ptrs,
                len_arr,
                fmt_arr,
                int(result_format),
            )
        finally:
            del keepalive

        if not res:
            raise RuntimeError(
                f"PQexecParams returned NULL for SQL {sql!r}: {self.error_message(conn)}"
            )
        self.results_allocated += 1
        obs = self._observe_and_clear(conn, res, phase="PQexecParams")
        return obs, param_meta

    def _observe_and_clear(self, conn: Any, res: Any, phase: str) -> dict[str, Any]:
        try:
            status_code = int(self.PQresultStatus(res))
            nrows = int(self.PQntuples(res))
            ncols = int(self.PQnfields(res))
            nparams = int(self.PQnparams(res))
            param_oids = [int(self.PQparamtype(res, idx)) for idx in range(nparams)]

            fields: list[dict[str, Any]] = []
            for col in range(ncols):
                fields.append(
                    {
                        "name": _decode_cstr(self.PQfname(res, col)),
                        "oid": int(self.PQftype(res, col)),
                        "size": int(self.PQfsize(res, col)),
                        "mod": int(self.PQfmod(res, col)),
                        "format": int(self.PQfformat(res, col)),
                        "table": int(self.PQftable(res, col)),
                        "attribute": int(self.PQftablecol(res, col)),
                    }
                )

            rows_text: list[list[str | None]] = []
            rows_hex: list[list[str | None]] = []
            cells: list[list[dict[str, Any]]] = []
            for r in range(nrows):
                r_text: list[str | None] = []
                r_hex: list[str | None] = []
                r_cells: list[dict[str, Any]] = []
                for col in range(ncols):
                    is_null = bool(self.PQgetisnull(res, r, col))
                    nbytes = int(self.PQgetlength(res, r, col))
                    if is_null:
                        r_text.append(None)
                        r_hex.append(None)
                        r_cells.append({"is_null": True, "length": nbytes, "hex": None})
                    else:
                        if nbytes == 0:
                            raw = b""
                        else:
                            ptr = self.PQgetvalue(res, r, col)
                            if not ptr:
                                raise RuntimeError(
                                    f"PQgetvalue returned NULL for non-null cell ({r}, {col}) with length={nbytes}"
                                )
                            raw = c.string_at(ptr, nbytes)
                        hex_val = raw.hex()
                        r_hex.append(hex_val)
                        if fields[col]["format"] == 0:
                            r_text.append(raw.decode("utf-8", errors="replace"))
                        else:
                            r_text.append(hex_val)
                        r_cells.append({"is_null": False, "length": nbytes, "hex": hex_val})
                rows_text.append(r_text)
                rows_hex.append(r_hex)
                cells.append(r_cells)

            error_fields: dict[str, str] = {}
            for code, _label in PG_DIAG_FIELDS:
                val = _decode_cstr(self.PQresultErrorField(res, ord(code)))
                if val:
                    error_fields[code] = val

            sqlstate = error_fields.get("C", "")
            tx = self.tx_status(conn)
            return {
                "phase": phase,
                "status": status_code,
                "sqlstate": sqlstate,
                "error_fields": error_fields,
                "error_message": _decode_cstr(self.PQresultErrorMessage(res)).strip(),
                "command": _decode_cstr(self.PQcmdStatus(res)),
                "cmd_tuples": _decode_cstr(self.PQcmdTuples(res)),
                "nrows": nrows,
                "ncols": ncols,
                "fields": fields,
                "param_oids": param_oids,
                "rows_text": rows_text,
                "rows_hex": rows_hex,
                "cells": cells,
                "transaction_status": tx,
                "connection_ok": self.status(conn) == CONNECTION_OK,
            }
        finally:
            self.PQclear(res)
            self.results_cleared += 1


class Pg19Runner:
    """Dual-endpoint (AsterSQL + PG 18.6 reference) libpq workflow runner & evidence recorder."""

    def __init__(self, case_slug: str, config: dict[str, Any], secrets: tuple[str, ...]) -> None:
        self.case_slug = case_slug
        self.config = config
        self.secrets = secrets
        self.run_id = config["run_id"].strip()
        self.case_id = str(config.get("case_id") or f"pg19_libpq_{case_slug}")
        self.backend = str(config.get("backend") or os.environ.get("PG19_BACKEND") or "unknown")
        self.evidence_dir = Path(config["evidence_dir"].strip())
        self.evidence_dir.mkdir(parents=True, exist_ok=True)
        self.table_name = make_run_table_name(case_slug, self.run_id)
        self.aster_dsn = config["aster_dsn"].strip()
        self.reference_dsn = config["reference_dsn"].strip()

        lib_path = resolve_libpq_path(config)
        self.pq = LibpqBinding(lib_path)

        self.step_seq: dict[str, int] = {"aster": 0, "reference": 0}
        self.assertions = 0
        self.active_conns: dict[str, Any] = {"aster": None, "reference": None}
        self.table_created: dict[str, bool] = {"aster": False, "reference": False}
        self.table_oid_map: dict[str, int] = {}
        self.protocol_observations: list[dict[str, Any]] = []
        self.environment_record: dict[str, Any] = {}

        # Truncate per-side jsonl streams for this fresh case run.
        for side in ("aster", "reference"):
            (self.evidence_dir / f"{side}.jsonl").write_text("", encoding="utf-8")

    def check(self, cond: bool, msg: str) -> None:
        self.assertions += 1
        if not cond:
            raise AssertionFailedError(redact_string(msg, self.secrets))

    def append_jsonl(self, side: str, record: dict[str, Any]) -> None:
        self.step_seq[side] += 1
        envelope = {
            "seq": self.step_seq[side],
            "ts_unix_ms": int(time.time() * 1000),
            "run_id": self.run_id,
            "case_id": self.case_id,
            "side": side,
            **record,
        }
        clean = sanitize_value(envelope, self.secrets)
        path = self.evidence_dir / f"{side}.jsonl"
        with path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(clean, ensure_ascii=False, sort_keys=True) + "\n")
            fh.flush()
            os.fsync(fh.fileno())

    def write_json(self, filename: str, payload: Any) -> Path:
        clean = sanitize_value(payload, self.secrets)
        path = self.evidence_dir / filename
        data = json.dumps(clean, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
        with path.open("w", encoding="utf-8") as fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
        return path

    def open_side(
        self,
        side: str,
        extra_params: dict[str, str] | None = None,
        mode_label: str = "default",
    ) -> Any:
        dsn = self.aster_dsn if side == "aster" else self.reference_dsn
        conn = self.pq.connect(dsn, extra_params=extra_params)
        if self.pq.status(conn) != CONNECTION_OK:
            err_msg = redact_string(self.pq.error_message(conn).strip(), self.secrets)
            self.pq.finish(conn)
            raise RuntimeError(
                f"{side} libpq connection failed (mode={mode_label}): {err_msg or 'unknown error'}"
            )
        self.active_conns[side] = conn
        info = {
            "phase": "connect",
            "mode": mode_label,
            "protocol_version": self.pq.protocol_version(conn),
            "full_protocol_version": self.pq.full_protocol_version(conn),
            "server_version_num": self.pq.server_version_num(conn),
            "server_version_param": self.pq.parameter_status(conn, "server_version"),
            "server_encoding_param": self.pq.parameter_status(conn, "server_encoding"),
            "client_encoding_param": self.pq.parameter_status(conn, "client_encoding"),
            "timezone_param": self.pq.parameter_status(conn, "TimeZone"),
            "transaction_status": self.pq.tx_status(conn),
            "backend_pid": self.pq.backend_pid(conn),
            "database": self.pq.db(conn),
            "user": self.pq.user(conn),
        }
        self.append_jsonl(side, info)
        return conn

    def close_side(self, side: str) -> None:
        conn = self.active_conns.get(side)
        if conn is not None:
            self.pq.finish(conn)
            self.active_conns[side] = None
            self.append_jsonl(side, {"phase": "close", "closed": True})

    def exec_simple(self, side: str, step: str, sql: str) -> dict[str, Any]:
        conn = self.active_conns[side]
        assert conn is not None, f"{side} connection is not open"
        obs = self.pq.exec_simple_observe(conn, sql)
        self.append_jsonl(
            side,
            {
                "step": step,
                "input": {"phase": "PQexec", "sql": sql},
                "observation": obs,
            },
        )
        return obs

    def exec_params(
        self,
        side: str,
        step: str,
        sql: str,
        param_types: list[int] | None = None,
        param_values: list[str | bytes | bytearray | None] | None = None,
        param_formats: list[int] | None = None,
        result_format: int = 0,
    ) -> dict[str, Any]:
        conn = self.active_conns[side]
        assert conn is not None, f"{side} connection is not open"
        obs, param_meta = self.pq.exec_params_observe(
            conn,
            sql,
            param_types=param_types,
            param_values=param_values,
            param_formats=param_formats,
            result_format=result_format,
        )
        self.append_jsonl(
            side,
            {
                "step": step,
                "input": {
                    "phase": "PQexecParams",
                    "sql": sql,
                    "param_types": param_types,
                    "params": param_meta,
                    "result_format": result_format,
                },
                "observation": obs,
            },
        )
        return obs

    def _scalar_sql(self, side: str, step: str, sql: str) -> str:
        obs = self.exec_simple(side, step, sql)
        self.check(
            obs["status"] == PGRES_TUPLES_OK and obs["nrows"] >= 1 and obs["ncols"] >= 1,
            f"{side} {step} ({sql}) did not return scalar row: status={obs['status']} err={obs['error_message']}",
        )
        val = obs["rows_text"][0][0]
        self.check(val is not None, f"{side} {step} returned NULL")
        return str(val)

    def probe_and_normalize_session(self, side: str, mode_label: str = "default") -> dict[str, Any]:
        conn = self.active_conns[side]
        assert conn is not None

        # Fix deterministic session state: UTF8, UTC, search_path=public.
        for label, sql in (
            ("set_client_encoding", "SET client_encoding TO 'UTF8'"),
            ("set_timezone", "SET TIME ZONE 'UTC'"),
            ("set_search_path", "SET search_path TO public"),
        ):
            obs = self.exec_simple(side, f"{mode_label}_{label}", sql)
            self.check(
                obs["status"] == PGRES_COMMAND_OK and obs["transaction_status"] == "I",
                f"{side} {sql} failed: status={obs['status']} tx={obs['transaction_status']} err={obs['error_message']}",
            )

        server_version = self._scalar_sql(side, f"{mode_label}_show_server_version", "SHOW server_version")
        server_version_num = self._scalar_sql(
            side, f"{mode_label}_show_server_version_num", "SHOW server_version_num"
        )
        version_banner = self._scalar_sql(side, f"{mode_label}_select_version", "SELECT version()")
        client_encoding = self._scalar_sql(
            side, f"{mode_label}_show_client_encoding", "SHOW client_encoding"
        )
        server_encoding = self._scalar_sql(
            side, f"{mode_label}_show_server_encoding", "SHOW server_encoding"
        )
        timezone = self._scalar_sql(side, f"{mode_label}_show_timezone", "SHOW TimeZone")
        search_path = self._scalar_sql(side, f"{mode_label}_show_search_path", "SHOW search_path")
        isolation_obs = self.exec_simple(
            side,
            f"{mode_label}_show_isolation",
            "SHOW default_transaction_isolation",
        )
        if (
            isolation_obs["status"] == PGRES_TUPLES_OK
            and isolation_obs["nrows"] >= 1
            and isolation_obs["ncols"] >= 1
            and isolation_obs["rows_text"][0][0] is not None
        ):
            isolation = str(isolation_obs["rows_text"][0][0])
        else:
            isolation = "uncollected"

        self.check(
            client_encoding.upper() == "UTF8",
            f"{side} client_encoding expected UTF8, got {client_encoding!r}",
        )
        self.check(
            timezone.upper() == "UTC",
            f"{side} TimeZone expected UTC, got {timezone!r}",
        )
        self.check(
            "public" in search_path,
            f"{side} search_path expected to include public, got {search_path!r}",
        )
        self.check(
            self.pq.tx_status(conn) == "I",
            f"{side} expected IDLE ('I') after session setup, got {self.pq.tx_status(conn)!r}",
        )

        info = {
            "mode": mode_label,
            "protocol_version": self.pq.protocol_version(conn),
            "full_protocol_version": self.pq.full_protocol_version(conn),
            "pq_server_version_num": self.pq.server_version_num(conn),
            "server_version": server_version,
            "server_version_num": server_version_num,
            "version": version_banner,
            "client_encoding": client_encoding,
            "server_encoding": server_encoding,
            "timezone": timezone,
            "search_path": search_path,
            "default_transaction_isolation": isolation,
            "transaction_status": self.pq.tx_status(conn),
            "database": self.pq.db(conn),
            "user": self.pq.user(conn),
        }

        if side == "reference":
            self.check(
                server_version_num == "180006"
                and self.pq.server_version_num(conn) == 180006
                and version_banner.startswith("PostgreSQL 18.6"),
                f"reference PostgreSQL must be 18.6 (180006), got server_version={server_version!r}, "
                f"server_version_num={server_version_num!r}, PQserverVersion={self.pq.server_version_num(conn)}, "
                f"version={version_banner!r}",
            )

        return info

    def freeze_environment(self, ref_info: dict[str, Any], aster_info: dict[str, Any]) -> None:
        self.environment_record = {
            "run_id": self.run_id,
            "case_id": self.case_id,
            "case_slug": self.case_slug,
            "backend": self.backend,
            "storage": self.config.get("storage", "unknown"),
            "authentication": self.config.get("authentication", "unknown"),
            "table_name": self.table_name,
            "timeout_seconds": self.config.get("timeout_seconds"),
            "cleanup_timeout_seconds": self.config.get("cleanup_timeout_seconds"),
            "client": {
                "name": "libpq",
                "target_version": "18.0+",
                "PQlibVersion": self.pq.lib_version,
                "library_path": str(self.pq.library_path),
                "library_sha256": self.pq.library_sha256,
                "python_version": sys.version,
                "python_executable": sys.executable,
                "platform": platform.platform(),
            },
            "endpoints": {
                "reference": {
                    "dsn_redacted": redact_dsn(self.reference_dsn),
                    **ref_info,
                },
                "aster": {
                    "dsn_redacted": redact_dsn(self.aster_dsn),
                    **aster_info,
                },
            },
            "table_oid_map": dict(self.table_oid_map),
            "protocol_modes": list(self.protocol_observations),
        }
        self.write_json("environment.json", self.environment_record)

    def _compare_fields(
        self,
        aster_obs: dict[str, Any],
        ref_obs: dict[str, Any],
        step: str,
        expect_table_origin: bool = True,
    ) -> None:
        af = aster_obs["fields"]
        rf = ref_obs["fields"]
        self.check(
            len(af) == len(rf),
            f"{step}: column count mismatch aster={len(af)} ref={len(rf)}",
        )
        for idx, (a_col, r_col) in enumerate(zip(af, rf)):
            for key in ("name", "oid", "size", "mod", "format"):
                self.check(
                    a_col[key] == r_col[key],
                    f"{step}: col[{idx}] {key} mismatch aster={a_col[key]!r} ref={r_col[key]!r} "
                    f"(aster={a_col}, ref={r_col})",
                )
            if expect_table_origin and r_col["table"] > 0:
                self.check(
                    a_col["table"] > 0,
                    f"{step}: col[{idx}] ({a_col['name']}) aster PQftable=0 while reference PQftable={r_col['table']}",
                )
                self.check(
                    a_col["attribute"] == r_col["attribute"],
                    f"{step}: col[{idx}] ({a_col['name']}) PQftablecol mismatch "
                    f"aster={a_col['attribute']} ref={r_col['attribute']}",
                )
                # Map dynamic table OIDs per-side (never assert raw OID equality across endpoints).
                for side_name, col_desc in (("aster", a_col), ("reference", r_col)):
                    if side_name not in self.table_oid_map:
                        self.table_oid_map[side_name] = col_desc["table"]
                    else:
                        self.check(
                            col_desc["table"] == self.table_oid_map[side_name],
                            f"{step}: {side_name} PQftable changed from {self.table_oid_map[side_name]} to {col_desc['table']}",
                        )
            elif not expect_table_origin:
                self.check(
                    a_col["table"] == r_col["table"] and a_col["attribute"] == r_col["attribute"],
                    f"{step}: col[{idx}] unexpected source origin aster=({a_col['table']},{a_col['attribute']}) "
                    f"ref=({r_col['table']},{r_col['attribute']})",
                )

    def compare_command(
        self,
        aster_obs: dict[str, Any],
        ref_obs: dict[str, Any],
        step: str,
        expected_tx: str,
        expected_cmd_tuples: str | None = None,
        expected_command: str | None = None,
    ) -> None:
        for side_name, obs in (("reference", ref_obs), ("aster", aster_obs)):
            self.check(
                obs["status"] == PGRES_COMMAND_OK,
                f"{step}: {side_name} expected PGRES_COMMAND_OK (1), got {obs['status']} "
                f"sqlstate={obs['sqlstate']!r} err={obs['error_message']!r}",
            )
            self.check(
                obs["transaction_status"] == expected_tx,
                f"{step}: {side_name} expected tx={expected_tx!r}, got {obs['transaction_status']!r}",
            )
            self.check(
                obs["connection_ok"],
                f"{step}: {side_name} connection became bad after command",
            )
        self.check(
            aster_obs["command"] == ref_obs["command"],
            f"{step}: command tag mismatch aster={aster_obs['command']!r} ref={ref_obs['command']!r}",
        )
        self.check(
            aster_obs["cmd_tuples"] == ref_obs["cmd_tuples"],
            f"{step}: cmd_tuples mismatch aster={aster_obs['cmd_tuples']!r} ref={ref_obs['cmd_tuples']!r}",
        )
        if expected_command is not None:
            self.check(
                aster_obs["command"] == expected_command,
                f"{step}: expected command tag {expected_command!r}, got {aster_obs['command']!r}",
            )
        if expected_cmd_tuples is not None:
            self.check(
                aster_obs["cmd_tuples"] == expected_cmd_tuples,
                f"{step}: expected cmd_tuples {expected_cmd_tuples!r}, got {aster_obs['cmd_tuples']!r}",
            )

    def compare_tuples(
        self,
        aster_obs: dict[str, Any],
        ref_obs: dict[str, Any],
        step: str,
        expected_tx: str,
        expected_rows_text: list[list[str | None]] | None = None,
        expected_rows_hex: list[list[str | None]] | None = None,
        expected_format: int | None = None,
        expect_table_origin: bool = True,
    ) -> None:
        for side_name, obs in (("reference", ref_obs), ("aster", aster_obs)):
            self.check(
                obs["status"] == PGRES_TUPLES_OK,
                f"{step}: {side_name} expected PGRES_TUPLES_OK (2), got {obs['status']} "
                f"sqlstate={obs['sqlstate']!r} err={obs['error_message']!r}",
            )
            self.check(
                obs["transaction_status"] == expected_tx,
                f"{step}: {side_name} expected tx={expected_tx!r}, got {obs['transaction_status']!r}",
            )
            self.check(
                obs["connection_ok"],
                f"{step}: {side_name} connection became bad after query",
            )
        self._compare_fields(aster_obs, ref_obs, step, expect_table_origin=expect_table_origin)
        if expected_format is not None:
            for col_idx, col_desc in enumerate(aster_obs["fields"]):
                self.check(
                    col_desc["format"] == expected_format,
                    f"{step}: col[{col_idx}] expected format={expected_format}, got {col_desc['format']}",
                )
        self.check(
            aster_obs["nrows"] == ref_obs["nrows"],
            f"{step}: nrows mismatch aster={aster_obs['nrows']} ref={ref_obs['nrows']}",
        )
        self.check(
            aster_obs["cells"] == ref_obs["cells"],
            f"{step}: cell payload/null/length mismatch aster={aster_obs['cells']} ref={ref_obs['cells']}",
        )
        self.check(
            aster_obs["rows_hex"] == ref_obs["rows_hex"],
            f"{step}: rows_hex mismatch aster={aster_obs['rows_hex']} ref={ref_obs['rows_hex']}",
        )
        self.check(
            aster_obs["command"] == ref_obs["command"],
            f"{step}: select command tag mismatch aster={aster_obs['command']!r} ref={ref_obs['command']!r}",
        )
        self.check(
            aster_obs["cmd_tuples"] == ref_obs["cmd_tuples"],
            f"{step}: select cmd_tuples mismatch aster={aster_obs['cmd_tuples']!r} ref={ref_obs['cmd_tuples']!r}",
        )
        if expected_rows_text is not None:
            self.check(
                aster_obs["rows_text"] == expected_rows_text,
                f"{step}: expected rows_text={expected_rows_text!r}, got {aster_obs['rows_text']!r}",
            )
        if expected_rows_hex is not None:
            self.check(
                aster_obs["rows_hex"] == expected_rows_hex,
                f"{step}: expected rows_hex={expected_rows_hex!r}, got {aster_obs['rows_hex']!r}",
            )

    def compare_error(
        self,
        aster_obs: dict[str, Any],
        ref_obs: dict[str, Any],
        step: str,
        expected_sqlstate: str,
        expected_tx: str,
    ) -> None:
        for side_name, obs in (("reference", ref_obs), ("aster", aster_obs)):
            self.check(
                obs["status"] == PGRES_FATAL_ERROR,
                f"{step}: {side_name} expected PGRES_FATAL_ERROR (7), got {obs['status']}",
            )
            self.check(
                obs["sqlstate"] == expected_sqlstate,
                f"{step}: {side_name} expected SQLSTATE={expected_sqlstate!r}, got {obs['sqlstate']!r} "
                f"(err={obs['error_message']!r})",
            )
            self.check(
                obs["transaction_status"] == expected_tx,
                f"{step}: {side_name} expected tx={expected_tx!r} after error/Sync, got {obs['transaction_status']!r}",
            )
            self.check(
                obs["connection_ok"],
                f"{step}: {side_name} connection unexpectedly closed after SQL error",
            )
        self.check(
            aster_obs["sqlstate"] == ref_obs["sqlstate"],
            f"{step}: SQLSTATE mismatch aster={aster_obs['sqlstate']!r} ref={ref_obs['sqlstate']!r}",
        )
        self.check(
            aster_obs["transaction_status"] == ref_obs["transaction_status"],
            f"{step}: tx status after error mismatch aster={aster_obs['transaction_status']!r} "
            f"ref={ref_obs['transaction_status']!r}",
        )

    def dual_simple(self, step: str, sql: str) -> tuple[dict[str, Any], dict[str, Any]]:
        ref_obs = self.exec_simple("reference", step, sql)
        aster_obs = self.exec_simple("aster", step, sql)
        return aster_obs, ref_obs

    def dual_params(
        self,
        step: str,
        sql: str,
        param_types: list[int] | None = None,
        param_values: list[str | bytes | bytearray | None] | None = None,
        param_formats: list[int] | None = None,
        result_format: int = 0,
    ) -> tuple[dict[str, Any], dict[str, Any]]:
        ref_obs = self.exec_params(
            "reference",
            step,
            sql,
            param_types=param_types,
            param_values=param_values,
            param_formats=param_formats,
            result_format=result_format,
        )
        aster_obs = self.exec_params(
            "aster",
            step,
            sql,
            param_types=param_types,
            param_values=param_values,
            param_formats=param_formats,
            result_format=result_format,
        )
        return aster_obs, ref_obs

    def create_table_both(self, step_prefix: str = "") -> None:
        sql = f"CREATE TABLE {self.table_name} (id integer PRIMARY KEY, v text)"
        step = f"{step_prefix}create_table"
        # Reset per-table OID map on each fresh CREATE TABLE (needed across Task 7 protocol modes).
        self.table_oid_map.clear()
        ref_obs = self.exec_simple("reference", step, sql)
        if ref_obs["status"] == PGRES_COMMAND_OK:
            self.table_created["reference"] = True
        aster_obs = self.exec_simple("aster", step, sql)
        if aster_obs["status"] == PGRES_COMMAND_OK:
            self.table_created["aster"] = True
        self.compare_command(
            aster_obs,
            ref_obs,
            step,
            expected_tx="I",
            expected_command="CREATE TABLE",
        )

    def drop_table_both(self, step_prefix: str = "") -> None:
        sql = f"DROP TABLE {self.table_name}"
        step = f"{step_prefix}drop_table"
        ref_obs = self.exec_simple("reference", step, sql)
        if ref_obs["status"] == PGRES_COMMAND_OK:
            self.table_created["reference"] = False
        aster_obs = self.exec_simple("aster", step, sql)
        if aster_obs["status"] == PGRES_COMMAND_OK:
            self.table_created["aster"] = False
        self.compare_command(
            aster_obs,
            ref_obs,
            step,
            expected_tx="I",
            expected_command="DROP TABLE",
        )

    # ------------------------------------------------------------------
    # Task 1: insert_read
    # ------------------------------------------------------------------
    def run_insert_read(self) -> None:
        self.create_table_both()
        tbl = self.table_name

        # Empty table readback (zero rows, full column metadata preserved).
        a, r = self.dual_simple("empty_table_select", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(a, r, "empty_table_select", expected_tx="I", expected_rows_text=[], expected_format=0)
        self.check(
            a["fields"][0]["oid"] == INT4_OID and a["fields"][1]["oid"] == TEXT_OID,
            f"empty_table_select expected OIDs (23, 25), got ({a['fields'][0]['oid']}, {a['fields'][1]['oid']})",
        )

        # Parameterized INSERT (1, 'one').
        a, r = self.dual_params(
            "insert_1_one",
            f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
            param_types=[INT4_OID, TEXT_OID],
            param_values=["1", "one"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(a, r, "insert_1_one", expected_tx="I", expected_cmd_tuples="1", expected_command="INSERT 0 1")

        # Primary key hit readback via PQexecParams.
        a, r = self.dual_params(
            "select_pk_hit",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, "select_pk_hit", expected_tx="I", expected_rows_text=[["1", "one"]], expected_format=0
        )

        # Primary key miss readback via PQexecParams (zero-row description preserved).
        a, r = self.dual_params(
            "select_pk_miss",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["999"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, "select_pk_miss", expected_tx="I", expected_rows_text=[], expected_format=0
        )

        # Full table readback confirms single persisted row.
        a, r = self.dual_simple("select_all_after_insert", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(
            a, r, "select_all_after_insert", expected_tx="I", expected_rows_text=[["1", "one"]], expected_format=0
        )

    # ------------------------------------------------------------------
    # Task 2: null_metadata
    # ------------------------------------------------------------------
    def run_null_metadata(self) -> None:
        self.create_table_both()
        tbl = self.table_name

        # Zero-row description in text mode before inserts.
        a, r = self.dual_params(
            "zero_row_text_desc",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["2"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, "zero_row_text_desc", expected_tx="I", expected_rows_text=[], expected_format=0
        )
        self.check(
            a["fields"][0]["name"] == "id"
            and a["fields"][0]["oid"] == INT4_OID
            and a["fields"][0]["size"] == 4
            and a["fields"][0]["mod"] == -1
            and a["fields"][1]["name"] == "v"
            and a["fields"][1]["oid"] == TEXT_OID
            and a["fields"][1]["size"] == -1
            and a["fields"][1]["mod"] == -1,
            f"zero_row_text_desc unexpected column metadata: {a['fields']}",
        )

        # Insert (2, SQL NULL) via null C pointer, (3, ''), and (4, 'NULL').
        for step, row_id, val in (
            ("insert_null", "2", None),
            ("insert_empty_str", "3", ""),
            ("insert_literal_null", "4", "NULL"),
        ):
            a, r = self.dual_params(
                step,
                f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
                param_types=[INT4_OID, TEXT_OID],
                param_values=[row_id, val],
                param_formats=[0, 0],
                result_format=0,
            )
            self.compare_command(a, r, step, expected_tx="I", expected_cmd_tuples="1", expected_command="INSERT 0 1")

        # Text-mode readback: distinguish NULL vs '' vs 'NULL' via PQgetisnull + PQgetlength.
        a, r = self.dual_simple("select_null_distinction_text", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(
            a,
            r,
            "select_null_distinction_text",
            expected_tx="I",
            expected_rows_text=[["2", None], ["3", ""], ["4", "NULL"]],
            expected_format=0,
        )
        self.check(
            a["cells"][0][1] == {"is_null": True, "length": 0, "hex": None}
            and a["cells"][1][1] == {"is_null": False, "length": 0, "hex": ""}
            and a["cells"][2][1] == {"is_null": False, "length": 4, "hex": b"NULL".hex()},
            f"NULL/empty/literal cell distinction mismatch: {a['cells']}",
        )

        # Binary-mode readback: explicit PQgetlength + length-aware reading (int4 contains NUL bytes).
        a, r = self.dual_params(
            "select_null_distinction_binary",
            f"SELECT id, v FROM {tbl} ORDER BY id",
            param_types=[],
            param_values=[],
            param_formats=[],
            result_format=1,
        )
        expected_bin_hex = [
            [struct.pack("!i", 2).hex(), None],
            [struct.pack("!i", 3).hex(), ""],
            [struct.pack("!i", 4).hex(), b"NULL".hex()],
        ]
        self.compare_tuples(
            a,
            r,
            "select_null_distinction_binary",
            expected_tx="I",
            expected_rows_hex=expected_bin_hex,
            expected_format=1,
        )
        self.check(
            a["cells"][0][0]["length"] == 4
            and a["cells"][0][1]["is_null"] is True
            and a["cells"][1][1] == {"is_null": False, "length": 0, "hex": ""}
            and a["cells"][2][1] == {"is_null": False, "length": 4, "hex": b"NULL".hex()},
            f"binary NULL/empty/literal cell distinction mismatch: {a['cells']}",
        )

        # Zero-row description in binary mode.
        a, r = self.dual_params(
            "zero_row_binary_desc",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=[struct.pack("!i", 999)],
            param_formats=[1],
            result_format=1,
        )
        self.compare_tuples(
            a, r, "zero_row_binary_desc", expected_tx="I", expected_rows_hex=[], expected_format=1
        )

        # Predicate verification for IS NULL, = '', = 'NULL'.
        for step, where_clause, exp_id in (
            ("where_is_null", "v IS NULL", "2"),
            ("where_empty_str", "v = ''", "3"),
            ("where_literal_null", "v = 'NULL'", "4"),
        ):
            a, r = self.dual_simple(step, f"SELECT id FROM {tbl} WHERE {where_clause} ORDER BY id")
            self.compare_tuples(a, r, step, expected_tx="I", expected_rows_text=[[exp_id]], expected_format=0)

    # ------------------------------------------------------------------
    # Task 3: update_delete
    # ------------------------------------------------------------------
    def run_update_delete(self) -> None:
        self.create_table_both()
        tbl = self.table_name

        # Independent initial state: (1, 'one'), (2, NULL), (3, 'remove').
        for step, row_id, val in (
            ("seed_1", "1", "one"),
            ("seed_2", "2", None),
            ("seed_3", "3", "remove"),
        ):
            a, r = self.dual_params(
                step,
                f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
                param_types=[INT4_OID, TEXT_OID],
                param_values=[row_id, val],
                param_formats=[0, 0],
                result_format=0,
            )
            self.compare_command(a, r, step, expected_tx="I", expected_cmd_tuples="1", expected_command="INSERT 0 1")

        a, r = self.dual_simple("verify_seed", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(
            a, r, "verify_seed", expected_tx="I", expected_rows_text=[["1", "one"], ["2", None], ["3", "remove"]]
        )

        # Parameterized UPDATE id=1 -> 'two' (1 row).
        a, r = self.dual_params(
            "update_1_two",
            f"UPDATE {tbl} SET v = $1 WHERE id = $2",
            param_types=[TEXT_OID, INT4_OID],
            param_values=["two", "1"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(a, r, "update_1_two", expected_tx="I", expected_cmd_tuples="1", expected_command="UPDATE 1")

        # Parameterized UPDATE id=2 -> '' (1 row; NULL -> non-null empty string).
        a, r = self.dual_params(
            "update_2_empty",
            f"UPDATE {tbl} SET v = $1 WHERE id = $2",
            param_types=[TEXT_OID, INT4_OID],
            param_values=["", "2"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(a, r, "update_2_empty", expected_tx="I", expected_cmd_tuples="1", expected_command="UPDATE 1")

        a, r = self.dual_simple("verify_after_updates", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(
            a, r, "verify_after_updates", expected_tx="I", expected_rows_text=[["1", "two"], ["2", ""], ["3", "remove"]]
        )
        self.check(
            a["cells"][1][1] == {"is_null": False, "length": 0, "hex": ""},
            f"id=2 should be non-null empty string after UPDATE, got {a['cells'][1][1]}",
        )

        # Parameterized DELETE id=3 (1 row).
        a, r = self.dual_params(
            "delete_3",
            f"DELETE FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["3"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_command(a, r, "delete_3", expected_tx="I", expected_cmd_tuples="1", expected_command="DELETE 1")

        a, r = self.dual_simple("verify_after_delete", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(
            a, r, "verify_after_delete", expected_tx="I", expected_rows_text=[["1", "two"], ["2", ""]]
        )

        # Non-existent id UPDATE and DELETE affect 0 rows with no side effects.
        a, r = self.dual_params(
            "update_missing_id",
            f"UPDATE {tbl} SET v = $1 WHERE id = $2",
            param_types=[TEXT_OID, INT4_OID],
            param_values=["ghost", "999"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(a, r, "update_missing_id", expected_tx="I", expected_cmd_tuples="0", expected_command="UPDATE 0")

        a, r = self.dual_params(
            "delete_missing_id",
            f"DELETE FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["999"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_command(a, r, "delete_missing_id", expected_tx="I", expected_cmd_tuples="0", expected_command="DELETE 0")

        # Subsequent legal query succeeds and shows unchanged two rows.
        a, r = self.dual_params(
            "select_after_noops",
            f"SELECT id, v FROM {tbl} WHERE id >= $1 ORDER BY id",
            param_types=[INT4_OID],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, "select_after_noops", expected_tx="I", expected_rows_text=[["1", "two"], ["2", ""]]
        )

    # ------------------------------------------------------------------
    # Task 4: commit
    # ------------------------------------------------------------------
    def run_commit(self) -> None:
        self.create_table_both()
        tbl = self.table_name

        # Verify I -> T transition on BEGIN.
        self.check(
            self.pq.tx_status(self.active_conns["aster"]) == "I"
            and self.pq.tx_status(self.active_conns["reference"]) == "I",
            "expected IDLE ('I') before BEGIN",
        )
        a, r = self.dual_simple("begin_txn", "BEGIN")
        self.compare_command(a, r, "begin_txn", expected_tx="T", expected_command="BEGIN")

        # Insert (3, 'committed') inside transaction.
        a, r = self.dual_params(
            "insert_3_committed",
            f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
            param_types=[INT4_OID, TEXT_OID],
            param_values=["3", "committed"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(
            a, r, "insert_3_committed", expected_tx="T", expected_cmd_tuples="1", expected_command="INSERT 0 1"
        )

        # Read back actual value inside the transaction.
        a, r = self.dual_params(
            "select_in_txn",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["3"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, "select_in_txn", expected_tx="T", expected_rows_text=[["3", "committed"]]
        )

        # COMMIT: verify T -> I transition on same PGconn.
        a, r = self.dual_simple("commit_txn", "COMMIT")
        self.compare_command(a, r, "commit_txn", expected_tx="I", expected_command="COMMIT")

        # Read back retained row on the SAME PGconn (no reconnect).
        a, r = self.dual_simple("select_after_commit", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(
            a, r, "select_after_commit", expected_tx="I", expected_rows_text=[["3", "committed"]]
        )

    # ------------------------------------------------------------------
    # Task 5: rollback
    # ------------------------------------------------------------------
    def run_rollback(self) -> None:
        self.create_table_both()
        tbl = self.table_name

        # Initial state: (1, 'two'), (2, ''), (3, 'committed').
        for step, row_id, val in (
            ("seed_1", "1", "two"),
            ("seed_2", "2", ""),
            ("seed_3", "3", "committed"),
        ):
            a, r = self.dual_params(
                step,
                f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
                param_types=[INT4_OID, TEXT_OID],
                param_values=[row_id, val],
                param_formats=[0, 0],
                result_format=0,
            )
            self.compare_command(a, r, step, expected_tx="I", expected_cmd_tuples="1", expected_command="INSERT 0 1")

        expected_initial = [["1", "two"], ["2", ""], ["3", "committed"]]
        a, r = self.dual_simple("verify_initial_rows", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(a, r, "verify_initial_rows", expected_tx="I", expected_rows_text=expected_initial)

        # BEGIN -> UPDATE id=1 -> 'rolled back'.
        a, r = self.dual_simple("begin_rollback_txn", "BEGIN")
        self.compare_command(a, r, "begin_rollback_txn", expected_tx="T", expected_command="BEGIN")

        a, r = self.dual_params(
            "update_1_rolled_back",
            f"UPDATE {tbl} SET v = $1 WHERE id = $2",
            param_types=[TEXT_OID, INT4_OID],
            param_values=["rolled back", "1"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(
            a, r, "update_1_rolled_back", expected_tx="T", expected_cmd_tuples="1", expected_command="UPDATE 1"
        )

        # Prove write actually occurred inside transaction before rolling back.
        a, r = self.dual_simple("select_in_txn_before_rollback", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(
            a,
            r,
            "select_in_txn_before_rollback",
            expected_tx="T",
            expected_rows_text=[["1", "rolled back"], ["2", ""], ["3", "committed"]],
        )

        # ROLLBACK: T -> I and full three rows restored.
        a, r = self.dual_simple("rollback_txn", "ROLLBACK")
        self.compare_command(a, r, "rollback_txn", expected_tx="I", expected_command="ROLLBACK")

        a, r = self.dual_simple("select_after_rollback", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(a, r, "select_after_rollback", expected_tx="I", expected_rows_text=expected_initial)

    # ------------------------------------------------------------------
    # Task 6: error_recovery
    # ------------------------------------------------------------------
    def run_error_recovery(self) -> None:
        self.create_table_both()
        tbl = self.table_name

        # Seed (1, 'two'), (2, ''), (3, 'committed').
        for step, row_id, val in (
            ("seed_1", "1", "two"),
            ("seed_2", "2", ""),
            ("seed_3", "3", "committed"),
        ):
            a, r = self.dual_params(
                step,
                f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
                param_types=[INT4_OID, TEXT_OID],
                param_values=[row_id, val],
                param_formats=[0, 0],
                result_format=0,
            )
            self.compare_command(a, r, step, expected_tx="I", expected_cmd_tuples="1", expected_command="INSERT 0 1")

        expected_three = [["1", "two"], ["2", ""], ["3", "committed"]]

        # BEGIN -> INSERT id=4 -> duplicate PK INSERT id=1.
        a, r = self.dual_simple("begin_err_txn", "BEGIN")
        self.compare_command(a, r, "begin_err_txn", expected_tx="T", expected_command="BEGIN")

        a, r = self.dual_params(
            "insert_4_transient",
            f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
            param_types=[INT4_OID, TEXT_OID],
            param_values=["4", "transient"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(
            a, r, "insert_4_transient", expected_tx="T", expected_cmd_tuples="1", expected_command="INSERT 0 1"
        )

        # Duplicate PK triggers SQLSTATE 23505 and ReadyForQuery('E') after Sync (Sync != ROLLBACK).
        a, r = self.dual_params(
            "insert_dup_pk_1",
            f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
            param_types=[INT4_OID, TEXT_OID],
            param_values=["1", "dup"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_error(a, r, "insert_dup_pk_1", expected_sqlstate="23505", expected_tx="E")

        # Subsequent parameterized SELECT while INERROR must fail with 25P02 and stay INERROR.
        a, r = self.dual_params(
            "select_inerror_25p02",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_error(a, r, "select_inerror_25p02", expected_sqlstate="25P02", expected_tx="E")

        # Subsequent simple query while INERROR also fails with 25P02 (Sync did not clear transaction error).
        a, r = self.dual_simple("simple_select_inerror_25p02", "SELECT 1")
        self.compare_error(a, r, "simple_select_inerror_25p02", expected_sqlstate="25P02", expected_tx="E")

        # ROLLBACK transitions E -> I on the same PGconn.
        a, r = self.dual_simple("rollback_after_error", "ROLLBACK")
        self.compare_command(a, r, "rollback_after_error", expected_tx="I", expected_command="ROLLBACK")

        # Confirm id=4 was rolled back and original 3 rows are intact.
        a, r = self.dual_simple("verify_rows_after_recovery", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(a, r, "verify_rows_after_recovery", expected_tx="I", expected_rows_text=expected_three)

        # Parameterized bound query for id=1 succeeds on the SAME recovered PGconn.
        a, r = self.dual_params(
            "bound_select_id_1_recovered",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, "bound_select_id_1_recovered", expected_tx="I", expected_rows_text=[["1", "two"]]
        )

    # ------------------------------------------------------------------
    # Task 7: protocol_formats
    # ------------------------------------------------------------------
    def _run_protocol_lifecycle_mode(
        self,
        mode_label: str,
        extra_params: dict[str, str] | None,
        expected_full_protocol: int | None,
    ) -> dict[str, Any]:
        """Execute full CREATE->INSERT->NULL->4-formats->UPDATE->COMMIT->ROLLBACK->ERROR->RECOVER->DELETE->DROP->CLOSE on one PGconn."""
        prefix = f"{mode_label}_"
        tbl = self.table_name

        ref_conn = self.open_side("reference", extra_params=extra_params, mode_label=mode_label)
        aster_conn = self.open_side("aster", extra_params=extra_params, mode_label=mode_label)

        ref_full = self.pq.full_protocol_version(ref_conn)
        aster_full = self.pq.full_protocol_version(aster_conn)
        ref_major = self.pq.protocol_version(ref_conn)
        aster_major = self.pq.protocol_version(aster_conn)

        self.check(ref_major == 3, f"{mode_label}: reference PQprotocolVersion expected 3, got {ref_major}")
        self.check(aster_major == 3, f"{mode_label}: aster PQprotocolVersion expected 3, got {aster_major}")
        if expected_full_protocol is not None:
            self.check(
                ref_full == expected_full_protocol,
                f"{mode_label}: reference PQfullProtocolVersion expected {expected_full_protocol}, got {ref_full}",
            )
            self.check(
                aster_full == expected_full_protocol,
                f"{mode_label}: aster PQfullProtocolVersion expected {expected_full_protocol} (no fallback), got {aster_full}",
            )
        else:
            self.check(
                ref_full in (30000, 30002),
                f"{mode_label}: reference default PQfullProtocolVersion unexpected: {ref_full}",
            )
            self.check(
                aster_full in (30000, 30002),
                f"{mode_label}: aster default PQfullProtocolVersion unexpected: {aster_full}",
            )

        ref_info = self.probe_and_normalize_session("reference", mode_label=mode_label)
        aster_info = self.probe_and_normalize_session("aster", mode_label=mode_label)

        mode_summary = {
            "mode": mode_label,
            "requested_params": dict(extra_params or {}),
            "reference_protocol_version": ref_major,
            "reference_full_protocol_version": ref_full,
            "aster_protocol_version": aster_major,
            "aster_full_protocol_version": aster_full,
        }
        self.protocol_observations.append(mode_summary)
        if not self.environment_record:
            self.freeze_environment(ref_info, aster_info)
        else:
            self.environment_record["protocol_modes"] = list(self.protocol_observations)
            self.write_json("environment.json", self.environment_record)

        # 1. CREATE
        self.create_table_both(step_prefix=prefix)

        # 2. INSERT + hit/miss
        a, r = self.dual_params(
            f"{prefix}insert_1",
            f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
            param_types=[INT4_OID, TEXT_OID],
            param_values=["1", "one"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(a, r, f"{prefix}insert_1", expected_tx="I", expected_cmd_tuples="1", expected_command="INSERT 0 1")

        a, r = self.dual_params(
            f"{prefix}select_hit_1",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(a, r, f"{prefix}select_hit_1", expected_tx="I", expected_rows_text=[["1", "one"]])

        # 3. NULL vs empty string vs literal 'NULL'
        for step_name, row_id, val in (
            ("insert_2_null", "2", None),
            ("insert_3_empty", "3", ""),
            ("insert_4_literal_null", "4", "NULL"),
        ):
            a, r = self.dual_params(
                f"{prefix}{step_name}",
                f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
                param_types=[INT4_OID, TEXT_OID],
                param_values=[row_id, val],
                param_formats=[0, 0],
                result_format=0,
            )
            self.compare_command(a, r, f"{prefix}{step_name}", expected_tx="I", expected_cmd_tuples="1", expected_command="INSERT 0 1")

        a, r = self.dual_simple(f"{prefix}select_null_check", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(
            a,
            r,
            f"{prefix}select_null_check",
            expected_tx="I",
            expected_rows_text=[["1", "one"], ["2", None], ["3", ""], ["4", "NULL"]],
        )

        # 4. All 4 text/binary directions for int4 & text parameters and results: (0,0), (1,0), (0,1), (1,1)
        directions = (
            ("text_in_text_out", 0, 0, 100, "dir_0_0"),
            ("bin_in_text_out", 1, 0, 101, "dir_1_0"),
            ("text_in_bin_out", 0, 1, 102, "dir_0_1"),
            ("bin_in_bin_out", 1, 1, 103, "dir_1_1"),
        )
        for dir_label, pfmt, rfmt, row_id, text_val in directions:
            id_param: str | bytes = str(row_id) if pfmt == 0 else struct.pack("!i", row_id)
            v_param: str | bytes = text_val if pfmt == 0 else text_val.encode("utf-8")

            a, r = self.dual_params(
                f"{prefix}{dir_label}_insert",
                f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
                param_types=[INT4_OID, TEXT_OID],
                param_values=[id_param, v_param],
                param_formats=[pfmt, pfmt],
                result_format=rfmt,
            )
            self.compare_command(
                a, r, f"{prefix}{dir_label}_insert", expected_tx="I", expected_cmd_tuples="1", expected_command="INSERT 0 1"
            )

            a, r = self.dual_params(
                f"{prefix}{dir_label}_select",
                f"SELECT id, v FROM {tbl} WHERE id = $1 AND v = $2",
                param_types=[INT4_OID, TEXT_OID],
                param_values=[id_param, v_param],
                param_formats=[pfmt, pfmt],
                result_format=rfmt,
            )
            if rfmt == 0:
                self.compare_tuples(
                    a,
                    r,
                    f"{prefix}{dir_label}_select",
                    expected_tx="I",
                    expected_rows_text=[[str(row_id), text_val]],
                    expected_format=0,
                )
            else:
                self.compare_tuples(
                    a,
                    r,
                    f"{prefix}{dir_label}_select",
                    expected_tx="I",
                    expected_rows_hex=[[struct.pack("!i", row_id).hex(), text_val.encode("utf-8").hex()]],
                    expected_format=1,
                )

        # Clean format probe rows (id >= 100) before continuing core lifecycle.
        a, r = self.dual_params(
            f"{prefix}delete_format_rows",
            f"DELETE FROM {tbl} WHERE id >= $1",
            param_types=[INT4_OID],
            param_values=["100"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_command(
            a, r, f"{prefix}delete_format_rows", expected_tx="I", expected_cmd_tuples="4", expected_command="DELETE 4"
        )

        # 5. UPDATE
        a, r = self.dual_params(
            f"{prefix}update_1_two",
            f"UPDATE {tbl} SET v = $1 WHERE id = $2",
            param_types=[TEXT_OID, INT4_OID],
            param_values=["two", "1"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(a, r, f"{prefix}update_1_two", expected_tx="I", expected_cmd_tuples="1", expected_command="UPDATE 1")

        a, r = self.dual_params(
            f"{prefix}update_2_empty",
            f"UPDATE {tbl} SET v = $1 WHERE id = $2",
            param_types=[TEXT_OID, INT4_OID],
            param_values=["", "2"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(a, r, f"{prefix}update_2_empty", expected_tx="I", expected_cmd_tuples="1", expected_command="UPDATE 1")

        # 6. COMMIT
        a, r = self.dual_simple(f"{prefix}begin_commit", "BEGIN")
        self.compare_command(a, r, f"{prefix}begin_commit", expected_tx="T", expected_command="BEGIN")

        a, r = self.dual_params(
            f"{prefix}insert_5_committed",
            f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
            param_types=[INT4_OID, TEXT_OID],
            param_values=["5", "committed"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(
            a, r, f"{prefix}insert_5_committed", expected_tx="T", expected_cmd_tuples="1", expected_command="INSERT 0 1"
        )

        a, r = self.dual_params(
            f"{prefix}select_5_in_txn",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["5"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(a, r, f"{prefix}select_5_in_txn", expected_tx="T", expected_rows_text=[["5", "committed"]])

        a, r = self.dual_simple(f"{prefix}commit", "COMMIT")
        self.compare_command(a, r, f"{prefix}commit", expected_tx="I", expected_command="COMMIT")

        a, r = self.dual_params(
            f"{prefix}select_5_after_commit",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["5"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, f"{prefix}select_5_after_commit", expected_tx="I", expected_rows_text=[["5", "committed"]]
        )

        # 7. ROLLBACK
        a, r = self.dual_simple(f"{prefix}begin_rollback", "BEGIN")
        self.compare_command(a, r, f"{prefix}begin_rollback", expected_tx="T", expected_command="BEGIN")

        a, r = self.dual_params(
            f"{prefix}update_1_rolled_back",
            f"UPDATE {tbl} SET v = $1 WHERE id = $2",
            param_types=[TEXT_OID, INT4_OID],
            param_values=["rolled back", "1"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(
            a, r, f"{prefix}update_1_rolled_back", expected_tx="T", expected_cmd_tuples="1", expected_command="UPDATE 1"
        )

        a, r = self.dual_params(
            f"{prefix}select_1_before_rollback",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, f"{prefix}select_1_before_rollback", expected_tx="T", expected_rows_text=[["1", "rolled back"]]
        )

        a, r = self.dual_simple(f"{prefix}rollback", "ROLLBACK")
        self.compare_command(a, r, f"{prefix}rollback", expected_tx="I", expected_command="ROLLBACK")

        a, r = self.dual_params(
            f"{prefix}select_1_after_rollback",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, f"{prefix}select_1_after_rollback", expected_tx="I", expected_rows_text=[["1", "two"]]
        )

        # 8. ERROR -> RECOVER
        a, r = self.dual_simple(f"{prefix}begin_error", "BEGIN")
        self.compare_command(a, r, f"{prefix}begin_error", expected_tx="T", expected_command="BEGIN")

        a, r = self.dual_params(
            f"{prefix}insert_6_transient",
            f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
            param_types=[INT4_OID, TEXT_OID],
            param_values=["6", "transient"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_command(
            a, r, f"{prefix}insert_6_transient", expected_tx="T", expected_cmd_tuples="1", expected_command="INSERT 0 1"
        )

        a, r = self.dual_params(
            f"{prefix}insert_dup_pk",
            f"INSERT INTO {tbl} (id, v) VALUES ($1, $2)",
            param_types=[INT4_OID, TEXT_OID],
            param_values=["1", "dup"],
            param_formats=[0, 0],
            result_format=0,
        )
        self.compare_error(a, r, f"{prefix}insert_dup_pk", expected_sqlstate="23505", expected_tx="E")

        a, r = self.dual_params(
            f"{prefix}select_inerror",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_error(a, r, f"{prefix}select_inerror", expected_sqlstate="25P02", expected_tx="E")

        a, r = self.dual_simple(f"{prefix}recover_rollback", "ROLLBACK")
        self.compare_command(a, r, f"{prefix}recover_rollback", expected_tx="I", expected_command="ROLLBACK")

        a, r = self.dual_params(
            f"{prefix}recovered_select_1",
            f"SELECT id, v FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["1"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_tuples(
            a, r, f"{prefix}recovered_select_1", expected_tx="I", expected_rows_text=[["1", "two"]]
        )

        # 9. DELETE
        a, r = self.dual_params(
            f"{prefix}delete_4",
            f"DELETE FROM {tbl} WHERE id = $1",
            param_types=[INT4_OID],
            param_values=["4"],
            param_formats=[0],
            result_format=0,
        )
        self.compare_command(a, r, f"{prefix}delete_4", expected_tx="I", expected_cmd_tuples="1", expected_command="DELETE 1")

        a, r = self.dual_simple(f"{prefix}select_before_drop", f"SELECT id, v FROM {tbl} ORDER BY id")
        self.compare_tuples(
            a,
            r,
            f"{prefix}select_before_drop",
            expected_tx="I",
            expected_rows_text=[["1", "two"], ["2", ""], ["3", ""], ["5", "committed"]],
        )

        # 10. DROP
        self.drop_table_both(step_prefix=prefix)

        # 11. CLOSE
        self.close_side("aster")
        self.close_side("reference")

        self.check(
            self.pq.results_allocated == self.pq.results_cleared,
            f"{mode_label}: PGresult leak detected allocated={self.pq.results_allocated} cleared={self.pq.results_cleared}",
        )
        self.check(
            self.pq.conns_opened == self.pq.conns_finished,
            f"{mode_label}: PGconn leak detected opened={self.pq.conns_opened} finished={self.pq.conns_finished}",
        )
        if self.environment_record:
            self.environment_record["table_oid_map"] = dict(self.table_oid_map)
            self.environment_record["protocol_modes"] = list(self.protocol_observations)
            self.write_json("environment.json", self.environment_record)
        return mode_summary

    def run_protocol_formats(self) -> None:
        # 1) Default negotiation
        self._run_protocol_lifecycle_mode("default", None, None)
        # 2) Explicit 3.0
        self._run_protocol_lifecycle_mode(
            "v30",
            {"min_protocol_version": "3.0", "max_protocol_version": "3.0"},
            30000,
        )
        # 3) Forced 3.2 (strict, no fallback to 3.0)
        self._run_protocol_lifecycle_mode(
            "v32",
            {"min_protocol_version": "3.2", "max_protocol_version": "3.2"},
            30002,
        )

    def cleanup_all(self) -> dict[str, Any]:
        """Always-run finally cleanup: ROLLBACK active T/E, DROP only this run's table, admin fallback if dead, PQfinish all."""
        cleanup_errors: list[str] = []
        side_records: dict[str, Any] = {}

        for side in ("aster", "reference"):
            rec: dict[str, Any] = {
                "rollback_attempted": False,
                "rollback_ok": True,
                "drop_attempted": False,
                "drop_ok": True,
                "fallback_conn_used": False,
                "connection_closed": False,
                "errors": [],
            }
            conn = self.active_conns.get(side)
            try:
                if conn is not None and self.pq.is_alive(conn):
                    tx = self.pq.tx_status(conn)
                    if tx in ("T", "E"):
                        rec["rollback_attempted"] = True
                        try:
                            rb = self.exec_simple(side, "cleanup_rollback", "ROLLBACK")
                            if rb["status"] != PGRES_COMMAND_OK or rb["transaction_status"] != "I":
                                rec["rollback_ok"] = False
                                msg = f"{side} cleanup ROLLBACK failed: status={rb['status']} tx={rb['transaction_status']}"
                                rec["errors"].append(msg)
                                cleanup_errors.append(msg)
                        except Exception as err:
                            rec["rollback_ok"] = False
                            msg = f"{side} cleanup ROLLBACK exception: {redact_string(str(err), self.secrets)}"
                            rec["errors"].append(msg)
                            cleanup_errors.append(msg)

                if self.table_created.get(side):
                    rec["drop_attempted"] = True
                    drop_sql = f"DROP TABLE IF EXISTS {self.table_name}"
                    dropped = False
                    if conn is not None and self.pq.is_alive(conn) and self.pq.tx_status(conn) == "I":
                        try:
                            dr = self.exec_simple(side, "cleanup_drop", drop_sql)
                            if dr["status"] == PGRES_COMMAND_OK:
                                dropped = True
                                self.table_created[side] = False
                        except Exception as err:
                            rec["errors"].append(
                                f"{side} primary-conn cleanup DROP error: {redact_string(str(err), self.secrets)}"
                            )

                    if not dropped:
                        rec["fallback_conn_used"] = True
                        fallback_conn = None
                        try:
                            dsn = self.aster_dsn if side == "aster" else self.reference_dsn
                            fallback_conn = self.pq.connect(dsn)
                            if self.pq.status(fallback_conn) != CONNECTION_OK:
                                msg = f"{side} admin fallback connect failed: {redact_string(self.pq.error_message(fallback_conn).strip(), self.secrets)}"
                                rec["drop_ok"] = False
                                rec["errors"].append(msg)
                                cleanup_errors.append(msg)
                            else:
                                obs = self.pq.exec_simple_observe(fallback_conn, drop_sql)
                                self.append_jsonl(
                                    side,
                                    {
                                        "step": "cleanup_drop_fallback",
                                        "input": {"phase": "PQexec", "sql": drop_sql},
                                        "observation": obs,
                                    },
                                )
                                if obs["status"] == PGRES_COMMAND_OK:
                                    dropped = True
                                    self.table_created[side] = False
                                else:
                                    rec["drop_ok"] = False
                                    msg = f"{side} admin fallback DROP failed: status={obs['status']} err={obs['error_message']}"
                                    rec["errors"].append(msg)
                                    cleanup_errors.append(msg)
                        except Exception as err:
                            rec["drop_ok"] = False
                            msg = f"{side} admin fallback DROP exception: {redact_string(str(err), self.secrets)}"
                            rec["errors"].append(msg)
                            cleanup_errors.append(msg)
                        finally:
                            if fallback_conn is not None:
                                self.pq.finish(fallback_conn)
            finally:
                if self.active_conns.get(side) is not None:
                    try:
                        self.close_side(side)
                        rec["connection_closed"] = True
                    except Exception as err:
                        msg = f"{side} PQfinish exception: {redact_string(str(err), self.secrets)}"
                        rec["errors"].append(msg)
                        cleanup_errors.append(msg)
                else:
                    rec["connection_closed"] = True
            side_records[side] = rec

        if self.pq.results_allocated != self.pq.results_cleared:
            cleanup_errors.append(
                f"PGresult leak: allocated={self.pq.results_allocated} cleared={self.pq.results_cleared}"
            )
        if self.pq.conns_opened != self.pq.conns_finished:
            cleanup_errors.append(
                f"PGconn leak: opened={self.pq.conns_opened} finished={self.pq.conns_finished}"
            )

        cleanup_payload = {
            "run_id": self.run_id,
            "case_id": self.case_id,
            "table_name": self.table_name,
            "sides": side_records,
            "handles": {
                "results_allocated": self.pq.results_allocated,
                "results_cleared": self.pq.results_cleared,
                "conns_opened": self.pq.conns_opened,
                "conns_finished": self.pq.conns_finished,
            },
            "cleanup_ok": len(cleanup_errors) == 0,
            "errors": cleanup_errors,
        }
        self.write_json("cleanup.json", cleanup_payload)
        return cleanup_payload

    def execute(self) -> int:
        primary_error: str | None = None
        error_kind: str = "none"

        def _on_signal(signum: int, _frame: Any) -> None:
            raise SignalAbortError(signum)

        prev_sigterm = signal.signal(signal.SIGTERM, _on_signal)
        prev_sigint = signal.signal(signal.SIGINT, _on_signal)

        try:
            if self.case_slug == "protocol_formats":
                self.run_protocol_formats()
            else:
                self.open_side("reference", mode_label="default")
                self.open_side("aster", mode_label="default")
                ref_info = self.probe_and_normalize_session("reference", mode_label="default")
                aster_info = self.probe_and_normalize_session("aster", mode_label="default")
                self.freeze_environment(ref_info, aster_info)

                dispatch = {
                    "insert_read": self.run_insert_read,
                    "null_metadata": self.run_null_metadata,
                    "update_delete": self.run_update_delete,
                    "commit": self.run_commit,
                    "rollback": self.run_rollback,
                    "error_recovery": self.run_error_recovery,
                }
                dispatch[self.case_slug]()
                # Update environment.json with final dynamic table OID mapping.
                self.environment_record["table_oid_map"] = dict(self.table_oid_map)
                self.write_json("environment.json", self.environment_record)
        except SignalAbortError as err:
            primary_error = redact_string(str(err), self.secrets)
            error_kind = "timeout"
        except AssertionFailedError as err:
            primary_error = redact_string(str(err), self.secrets)
            error_kind = "failed"
        except Exception as err:
            tb = traceback.format_exc()
            primary_error = redact_string(f"{type(err).__name__}: {err}\n{tb}", self.secrets)
            error_kind = "exception"
        finally:
            signal.signal(signal.SIGTERM, prev_sigterm)
            signal.signal(signal.SIGINT, prev_sigint)
            cleanup_payload = self.cleanup_all()

        cleanup_ok = bool(cleanup_payload["cleanup_ok"])
        failed_count = 1 if (error_kind == "failed" or (primary_error is None and not cleanup_ok)) else 0
        exception_count = 1 if error_kind == "exception" else 0
        timeout_count = 1 if error_kind == "timeout" else 0
        passed = (
            primary_error is None
            and cleanup_ok
            and self.assertions > 0
            and failed_count == 0
            and exception_count == 0
            and timeout_count == 0
        )
        effective_count = 1 if passed else 0

        evidence_hashes: dict[str, str | None] = {}
        for name in ("environment.json", "aster.jsonl", "reference.jsonl", "cleanup.json"):
            p = self.evidence_dir / name
            if p.is_file():
                evidence_hashes[name] = sha256_file(p)

        summary = {
            "case_id": self.case_id,
            "case_slug": self.case_slug,
            "run_id": self.run_id,
            "backend": self.backend,
            "table_name": self.table_name,
            "passed": passed,
            "cleanup_ok": cleanup_ok,
            "discovered": 1,
            "executed": 1,
            "effective": effective_count,
            "failed": failed_count,
            "exceptions": exception_count,
            "timeouts": timeout_count,
            "skipped": 0,
            "assertions": self.assertions,
            "primary_error": primary_error,
            "cleanup_errors": cleanup_payload["errors"],
            "table_oid_map": dict(self.table_oid_map),
            "evidence_sha256": evidence_hashes,
        }
        self.write_json("summary.json", summary)

        if primary_error is not None:
            sys.stderr.write(f"[{self.case_id}] primary_error: {primary_error}\n")
            if not cleanup_ok:
                sys.stderr.write(
                    f"[{self.case_id}] cleanup_errors: {cleanup_payload['errors']}\n"
                )
            sys.stderr.flush()
            return 1

        if not cleanup_ok:
            sys.stderr.write(
                f"[{self.case_id}] cleanup_errors: {cleanup_payload['errors']}\n"
            )
            sys.stderr.flush()
            return 1

        sys.stdout.write(
            f"[{self.case_id}] PASSED (assertions={self.assertions}, "
            f"PQlibVersion={self.pq.lib_version}, backend={self.backend})\n"
        )
        sys.stdout.flush()
        return 0


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="PG19 real libpq 18 differential workflow harness"
    )
    parser.add_argument(
        "--case",
        required=True,
        choices=CASES,
        help="Single PG19 libpq business scenario slug to execute",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        config, secrets = load_pg19_config()
    except Exception as err:
        sys.stderr.write(f"[pg19_libpq_{args.case}] config_error: {err}\n")
        sys.stderr.flush()
        return 2

    try:
        runner = Pg19Runner(args.case, config, secrets)
    except Exception as err:
        msg = redact_string(f"{type(err).__name__}: {err}", secrets)
        sys.stderr.write(f"[pg19_libpq_{args.case}] init_error: {msg}\n")
        sys.stderr.flush()
        # Persist failure summary if evidence_dir is writable so harness diagnostics remain structured.
        try:
            ev_dir = Path(config["evidence_dir"].strip())
            ev_dir.mkdir(parents=True, exist_ok=True)
            case_id = str(config.get("case_id") or f"pg19_libpq_{args.case}")
            fail_summary = {
                "case_id": case_id,
                "case_slug": args.case,
                "run_id": config["run_id"].strip(),
                "passed": False,
                "cleanup_ok": True,
                "discovered": 1,
                "executed": 1,
                "effective": 0,
                "failed": 0,
                "exceptions": 1,
                "timeouts": 0,
                "skipped": 0,
                "assertions": 0,
                "primary_error": msg,
                "cleanup_errors": [],
            }
            (ev_dir / "summary.json").write_text(
                json.dumps(sanitize_value(fail_summary, secrets), indent=2, sort_keys=True) + "\n",
                encoding="utf-8",
            )
        except Exception:
            pass
        return 2

    return runner.execute()


if __name__ == "__main__":
    raise SystemExit(main())
