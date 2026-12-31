# Copyright 2026 AsterSQL.
"""Shared libpq ctypes harness and raw PostgreSQL wire helper for pg16 differential probes."""
from __future__ import annotations

import ctypes as c
import json
import os
from pathlib import Path
import signal
import socket
import struct
import sys
from typing import Any

sys.dont_write_bytecode = True

PROTOCOL_VERSION_30 = 3 << 16
PROTOCOL_VERSION_31 = (3 << 16) | 1
PROTOCOL_VERSION_32 = (3 << 16) | 2
CANCEL_REQUEST_CODE = 80877102
SSL_REQUEST_CODE = 80877103
GSS_REQUEST_CODE = 80877104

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

_SENSITIVE_KEY_TOKENS = (
    "password",
    "secret",
    "cancel_key",
    "dsn",
    "auth_data",
    "scram",
)


class CancelResult(tuple):
    """Tuple (ok, error_message) whose truthiness reflects ok."""

    def __new__(cls, ok: bool, error: str = "") -> "CancelResult":
        return super().__new__(cls, (bool(ok), error))

    def __bool__(self) -> bool:
        return bool(self[0])


def _to_bytes(val: str | bytes) -> bytes:
    if isinstance(val, bytes):
        return val
    return val.encode("utf-8")


def _decode_cstr(raw: bytes | None) -> str:
    if not raw:
        return ""
    return raw.decode("utf-8", errors="replace")


class LibpqClient:
    """Thin ctypes wrapper over system libpq specified by PG_LIBPQ_LIBRARY."""

    def __init__(self, library_path: str | None = None) -> None:
        lib_path = library_path or os.environ["PG_LIBPQ_LIBRARY"]
        self._lib = c.CDLL(lib_path)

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
        bind("PQdescribePortal", p, p, s)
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
        bind("PQntuples", i, p)
        bind("PQnfields", i, p)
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
        bind("PQlibVersion", i)
        bind("PQserverVersion", i, p)
        bind("PQprotocolVersion", i, p)
        bind("PQtransactionStatus", i, p)
        bind("PQparameterStatus", s, p, s)
        bind("PQbackendPID", i, p)
        bind("PQdb", s, p)
        bind("PQuser", s, p)
        bind("PQcmdStatus", s, p)
        bind("PQcmdTuples", s, p)
        bind("PQerrorMessage", s, p)
        bind("PQgetCancel", p, p)
        bind("PQfreeCancel", None, p)
        bind("PQcancel", i, p, s, i)
        bind("PQsendQuery", i, p, s)
        bind("PQgetResult", p, p)
        bind("PQflush", i, p)

    def connect_dsn(self, dsn: str | bytes) -> Any:
        return self.PQconnectdb(_to_bytes(dsn))

    def connect_params(
        self,
        keywords: list[str | bytes],
        values: list[str | bytes],
        expand_dbname: int = 1,
    ) -> Any:
        if len(keywords) != len(values):
            raise ValueError("keywords and values must have equal length")
        n = len(keywords)
        k_bytes = [_to_bytes(k) for k in keywords]
        v_bytes = [_to_bytes(v) for v in values]
        k_arr = (c.c_char_p * (n + 1))(*k_bytes, None)
        v_arr = (c.c_char_p * (n + 1))(*v_bytes, None)
        return self.PQconnectdbParams(k_arr, v_arr, int(expand_dbname))

    def finish(self, conn: Any) -> None:
        if conn:
            self.PQfinish(conn)

    def status(self, conn: Any) -> int:
        return int(self.PQstatus(conn))

    def error_message(self, conn: Any) -> str:
        return _decode_cstr(self.PQerrorMessage(conn))

    def parameter_status(self, conn: Any, name: str | bytes) -> str | None:
        raw = self.PQparameterStatus(conn, _to_bytes(name))
        if raw is None:
            return None
        return raw.decode("utf-8", errors="replace")

    def transaction_status(self, conn: Any) -> int:
        return int(self.PQtransactionStatus(conn))

    def protocol_version(self, conn: Any) -> int:
        return int(self.PQprotocolVersion(conn))

    def server_version(self, conn: Any) -> int:
        return int(self.PQserverVersion(conn))

    def lib_version(self) -> int:
        return int(self.PQlibVersion())

    def backend_pid(self, conn: Any) -> int:
        return int(self.PQbackendPID(conn))

    def db(self, conn: Any) -> str:
        return _decode_cstr(self.PQdb(conn))

    def user(self, conn: Any) -> str:
        return _decode_cstr(self.PQuser(conn))

    def exec_simple(self, conn: Any, sql: str | bytes) -> Any:
        return self.PQexec(conn, _to_bytes(sql))

    def _pack_params(
        self,
        param_values: list[str | bytes | bytearray | None] | None,
        param_lengths: list[int] | None,
        param_formats: list[int] | None,
    ) -> tuple[int, Any, Any, Any, list[Any]]:
        if not param_values:
            return 0, None, None, None, []
        n = len(param_values)
        keepalive: list[Any] = []
        val_ptrs = (c.c_void_p * n)()
        computed_lengths: list[int] = []
        for idx, val in enumerate(param_values):
            if val is None:
                val_ptrs[idx] = None
                computed_lengths.append(0)
            elif isinstance(val, str):
                raw = val.encode("utf-8")
                buf = c.create_string_buffer(raw, len(raw) + 1)
                keepalive.append(buf)
                val_ptrs[idx] = c.addressof(buf)
                computed_lengths.append(len(raw))
            else:
                raw = bytes(val)
                buf = c.create_string_buffer(raw, len(raw) + 1)
                keepalive.append(buf)
                val_ptrs[idx] = c.addressof(buf)
                computed_lengths.append(len(raw))

        lens_list = computed_lengths if param_lengths is None else list(param_lengths)
        len_arr = (c.c_int * n)(*[int(x) for x in lens_list])
        if param_formats is None:
            fmt_arr = None
        else:
            fmt_arr = (c.c_int * n)(*[int(x) for x in param_formats])
        return n, val_ptrs, len_arr, fmt_arr, keepalive

    def exec_params(
        self,
        conn: Any,
        sql: str | bytes,
        param_types: list[int] | None = None,
        param_values: list[str | bytes | bytearray | None] | None = None,
        param_lengths: list[int] | None = None,
        param_formats: list[int] | None = None,
        result_format: int = 0,
    ) -> Any:
        n, val_ptrs, len_arr, fmt_arr, keepalive = self._pack_params(
            param_values, param_lengths, param_formats
        )
        type_arr = None
        if param_types:
            type_arr = (c.c_uint * len(param_types))(*[int(t) for t in param_types])
            if n == 0:
                n = len(param_types)
        try:
            return self.PQexecParams(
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

    def prepare(
        self,
        conn: Any,
        name: str | bytes,
        sql: str | bytes,
        param_types: list[int] | None = None,
    ) -> Any:
        if param_types:
            n = len(param_types)
            type_arr = (c.c_uint * n)(*[int(t) for t in param_types])
        else:
            n = 0
            type_arr = None
        return self.PQprepare(conn, _to_bytes(name), _to_bytes(sql), n, type_arr)

    def describe_prepared(self, conn: Any, name: str | bytes) -> Any:
        return self.PQdescribePrepared(conn, _to_bytes(name))

    def describe_portal(self, conn: Any, name: str | bytes) -> Any:
        return self.PQdescribePortal(conn, _to_bytes(name))

    def exec_prepared(
        self,
        conn: Any,
        name: str | bytes,
        param_values: list[str | bytes | bytearray | None] | None = None,
        param_lengths: list[int] | None = None,
        param_formats: list[int] | None = None,
        result_format: int = 0,
    ) -> Any:
        n, val_ptrs, len_arr, fmt_arr, keepalive = self._pack_params(
            param_values, param_lengths, param_formats
        )
        try:
            return self.PQexecPrepared(
                conn,
                _to_bytes(name),
                n,
                val_ptrs,
                len_arr,
                fmt_arr,
                int(result_format),
            )
        finally:
            del keepalive

    def cancel(self, conn: Any) -> CancelResult:
        cancel_obj = self.PQgetCancel(conn)
        if not cancel_obj:
            return CancelResult(False, "PQgetCancel returned NULL")
        try:
            errbuf = c.create_string_buffer(256)
            ok = self.PQcancel(cancel_obj, errbuf, len(errbuf))
            return CancelResult(bool(ok), errbuf.value.decode("utf-8", errors="replace"))
        finally:
            self.PQfreeCancel(cancel_obj)


def observe(pq: LibpqClient, result: Any) -> dict[str, Any]:
    """Extract structured result metadata, errors, rows (hex and text), and clear PGresult."""
    assert result, "libpq returned no result"
    try:
        ncols = int(pq.PQnfields(result))
        nrows = int(pq.PQntuples(result))
        fields: list[dict[str, Any]] = []
        for col in range(ncols):
            fields.append(
                {
                    "name": _decode_cstr(pq.PQfname(result, col)),
                    "oid": int(pq.PQftype(result, col)),
                    "size": int(pq.PQfsize(result, col)),
                    "mod": int(pq.PQfmod(result, col)),
                    "format": int(pq.PQfformat(result, col)),
                    "table": int(pq.PQftable(result, col)),
                    "attribute": int(pq.PQftablecol(result, col)),
                }
            )
        rows: list[list[str | None]] = []
        rows_text: list[list[str | None]] = []
        for row_idx in range(nrows):
            row_hex: list[str | None] = []
            row_txt: list[str | None] = []
            for col_idx in range(ncols):
                if pq.PQgetisnull(result, row_idx, col_idx):
                    row_hex.append(None)
                    row_txt.append(None)
                else:
                    nbytes = int(pq.PQgetlength(result, row_idx, col_idx))
                    if nbytes == 0:
                        raw = b""
                    else:
                        ptr = pq.PQgetvalue(result, row_idx, col_idx)
                        raw = c.string_at(ptr, nbytes)
                    row_hex.append(raw.hex())
                    if fields[col_idx]["format"] == 0:
                        row_txt.append(raw.decode("utf-8", errors="replace"))
                    else:
                        row_txt.append(raw.hex())
            rows.append(row_hex)
            rows_text.append(row_txt)
        errors = {
            ch: _decode_cstr(pq.PQresultErrorField(result, ord(ch)))
            for ch in "SVCMDHP"
        }
        return {
            "status": int(pq.PQresultStatus(result)),
            "errors": errors,
            "fields": fields,
            "rows": rows,
            "rows_text": rows_text,
            "command": _decode_cstr(pq.PQcmdStatus(result)),
            "cmd_tuples": _decode_cstr(pq.PQcmdTuples(result)),
        }
    finally:
        pq.PQclear(result)


def parse_error_fields(body: bytes) -> dict[str, str]:
    fields: dict[str, str] = {}
    pos = 0
    while pos < len(body):
        code = body[pos]
        pos += 1
        if code == 0:
            break
        end = body.index(0, pos)
        fields[chr(code)] = body[pos:end].decode("utf-8", errors="replace")
        pos = end + 1
    return fields


def parse_row_desc(body: bytes) -> list[dict[str, Any]]:
    (count,) = struct.unpack_from("!H", body, 0)
    pos = 2
    fields: list[dict[str, Any]] = []
    for _ in range(count):
        end = body.index(0, pos)
        name = body[pos:end].decode("utf-8", errors="replace")
        pos = end + 1
        table, attribute, oid, size, mod, fmt = struct.unpack_from("!IhIhih", body, pos)
        pos += 18
        fields.append(
            {
                "name": name,
                "table": table,
                "attribute": attribute,
                "oid": oid,
                "size": size,
                "mod": mod,
                "format": fmt,
            }
        )
    return fields


def parse_data_row(body: bytes) -> list[bytes | None]:
    (count,) = struct.unpack_from("!H", body, 0)
    pos = 2
    cols: list[bytes | None] = []
    for _ in range(count):
        (ln,) = struct.unpack_from("!i", body, pos)
        pos += 4
        if ln == -1:
            cols.append(None)
        else:
            cols.append(body[pos : pos + ln])
            pos += ln
    return cols


def parse_param_desc(body: bytes) -> list[int]:
    (count,) = struct.unpack_from("!H", body, 0)
    if count == 0:
        return []
    return list(struct.unpack_from(f"!{count}I", body, 2))


def build_parse(stmt: str, sql: str, oids: list[int] | None = None) -> bytes:
    oid_list = list(oids) if oids else []
    out = bytearray()
    out.extend(stmt.encode("utf-8"))
    out.append(0)
    out.extend(sql.encode("utf-8"))
    out.append(0)
    out.extend(struct.pack("!H", len(oid_list)))
    for oid in oid_list:
        out.extend(struct.pack("!I", int(oid)))
    return bytes(out)


def build_bind(
    portal: str,
    stmt: str,
    param_formats: list[int],
    params: list[bytes | str | None],
    result_formats: list[int],
) -> bytes:
    out = bytearray()
    out.extend(portal.encode("utf-8"))
    out.append(0)
    out.extend(stmt.encode("utf-8"))
    out.append(0)
    out.extend(struct.pack("!H", len(param_formats)))
    for fmt in param_formats:
        out.extend(struct.pack("!H", int(fmt)))
    out.extend(struct.pack("!H", len(params)))
    for param in params:
        if param is None:
            out.extend(struct.pack("!i", -1))
        else:
            raw = param.encode("utf-8") if isinstance(param, str) else bytes(param)
            out.extend(struct.pack("!i", len(raw)))
            out.extend(raw)
    out.extend(struct.pack("!H", len(result_formats)))
    for fmt in result_formats:
        out.extend(struct.pack("!H", int(fmt)))
    return bytes(out)


def build_describe(kind: str, name: str) -> bytes:
    return kind.encode("ascii")[:1] + name.encode("utf-8") + b"\x00"


def build_execute(portal: str, max_rows: int = 0) -> bytes:
    return portal.encode("utf-8") + b"\x00" + struct.pack("!I", int(max_rows))


def build_close(kind: str, name: str) -> bytes:
    return kind.encode("ascii")[:1] + name.encode("utf-8") + b"\x00"


class RawPgWire:
    """Raw TCP PostgreSQL v3 framing helper for malformed/edge frames libpq cannot send."""

    parse_error_fields = staticmethod(parse_error_fields)
    parse_row_desc = staticmethod(parse_row_desc)
    parse_data_row = staticmethod(parse_data_row)
    parse_param_desc = staticmethod(parse_param_desc)
    build_parse = staticmethod(build_parse)
    build_bind = staticmethod(build_bind)
    build_describe = staticmethod(build_describe)
    build_execute = staticmethod(build_execute)
    build_close = staticmethod(build_close)

    def __init__(self, host: str, port: int, timeout: float = 5.0) -> None:
        self.host = host
        self.port = int(port)
        self.timeout = float(timeout)
        self.sock: socket.socket | None = socket.create_connection(
            (self.host, self.port), timeout=self.timeout
        )
        self.sock.settimeout(self.timeout)

    def __enter__(self) -> "RawPgWire":
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> bool:
        self.close()
        return False

    def close(self) -> None:
        if self.sock is not None:
            try:
                self.sock.close()
            finally:
                self.sock = None

    def send_raw(self, data: bytes) -> None:
        assert self.sock is not None, "RawPgWire socket is closed"
        self.sock.sendall(data)

    def send_startup(self, version: int, params: list[tuple[str, str]]) -> None:
        body = bytearray(struct.pack("!I", int(version)))
        for key, val in params:
            body.extend(_to_bytes(key))
            body.append(0)
            body.extend(_to_bytes(val))
            body.append(0)
        body.append(0)
        frame = struct.pack("!I", len(body) + 4) + bytes(body)
        self.send_raw(frame)

    def send_cancel(self, pid: int, secret: bytes) -> None:
        body = struct.pack("!II", CANCEL_REQUEST_CODE, int(pid)) + bytes(secret)
        frame = struct.pack("!I", len(body) + 4) + body
        self.send_raw(frame)

    def send_msg(self, tag: bytes | str, body: bytes = b"") -> None:
        tag_b = tag.encode("ascii") if isinstance(tag, str) else bytes(tag)
        if len(tag_b) != 1:
            raise ValueError(f"wire message tag must be 1 byte, got {tag_b!r}")
        frame = tag_b + struct.pack("!I", len(body) + 4) + body
        self.send_raw(frame)

    def _recv_exact(self, n: int, allow_eof_at_start: bool = False) -> bytes | None:
        assert self.sock is not None, "RawPgWire socket is closed"
        buf = bytearray()
        while len(buf) < n:
            try:
                chunk = self.sock.recv(n - len(buf))
            except (ConnectionResetError, BrokenPipeError):
                if allow_eof_at_start and not buf:
                    return None
                return None
            if not chunk:
                if allow_eof_at_start and not buf:
                    return None
                return None
            buf.extend(chunk)
        return bytes(buf)

    def read_msg(self) -> tuple[bytes, bytes] | None:
        tag = self._recv_exact(1, allow_eof_at_start=True)
        if tag is None:
            return None
        header = self._recv_exact(4)
        if header is None:
            return None
        (length,) = struct.unpack("!I", header)
        if length < 4:
            raise ValueError(f"invalid backend message length {length} for tag {tag!r}")
        body_len = length - 4
        if body_len == 0:
            return (tag, b"")
        body = self._recv_exact(body_len)
        if body is None:
            return None
        return (tag, body)

    def read_until_ready(self) -> list[tuple[bytes, bytes]]:
        msgs: list[tuple[bytes, bytes]] = []
        while True:
            msg = self.read_msg()
            if msg is None:
                break
            msgs.append(msg)
            if msg[0] == b"Z":
                break
        return msgs


def _sanitize_value(value: Any, forbidden_substrings: tuple[str, ...]) -> Any:
    if isinstance(value, dict):
        sanitized: dict[str, Any] = {}
        for k, v in value.items():
            k_str = str(k)
            k_low = k_str.lower()
            if any(tok in k_low for tok in _SENSITIVE_KEY_TOKENS):
                sanitized[k_str] = "<redacted>"
            else:
                sanitized[k_str] = _sanitize_value(v, forbidden_substrings)
        return sanitized
    if isinstance(value, (list, tuple)):
        return [_sanitize_value(item, forbidden_substrings) for item in value]
    if isinstance(value, str):
        out = value
        for secret in forbidden_substrings:
            if secret and secret in out:
                out = out.replace(secret, "<redacted>")
        return out
    return value


class Pg16Harness:
    """Lifecycle, differential helper, cleanup manager, and evidence recorder for pg16 probes."""

    def __init__(self, task_id: str, port: int, database: str) -> None:
        self.task_id = task_id
        self.port = int(port)
        self.database = database
        self.pq = LibpqClient()
        self.native_dsn = f"host=127.0.0.1 port={self.port} user=root dbname={self.database}"
        self.reference_dsn = os.environ.get("PG18_REFERENCE_DSN")
        self._connections: list[tuple[Any, str]] = []
        self._closed_ids: set[int] = set()
        self._cleanup_sql: list[tuple[Any | None, str]] = []
        self._evidence: list[dict[str, Any]] = []
        self._redactions: set[str] = set()
        if self.reference_dsn:
            self._redactions.add(self.reference_dsn)
        self.last_connect_error: str = ""

        def _on_signal(signum: int, _frame: Any) -> None:
            raise SystemExit(128 + signum)

        signal.signal(signal.SIGTERM, _on_signal)
        signal.signal(signal.SIGINT, _on_signal)

    def __enter__(self) -> "Pg16Harness":
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> bool:
        cleanup_errors: list[str] = []
        try:
            for conn, _side in list(self._connections):
                if id(conn) in self._closed_ids:
                    continue
                try:
                    if self.pq.status(conn) == CONNECTION_OK:
                        tx = self.pq.transaction_status(conn)
                        if tx in (PQTRANS_INTRANS, PQTRANS_INERROR):
                            res = self.pq.exec_simple(conn, "ROLLBACK")
                            if res:
                                observe(self.pq, res)
                except Exception as err:
                    cleanup_errors.append(f"rollback: {err}")

            if self._cleanup_sql:
                fallback_native = None
                for conn, side in self._connections:
                    if side == "native" and id(conn) not in self._closed_ids:
                        if self.pq.status(conn) == CONNECTION_OK:
                            fallback_native = conn
                            break
                opened_temp = None
                for target_conn, sql in reversed(self._cleanup_sql):
                    conn_to_use = target_conn
                    if conn_to_use is None or id(conn_to_use) in self._closed_ids:
                        if fallback_native is not None:
                            conn_to_use = fallback_native
                        else:
                            if opened_temp is None:
                                opened_temp = self.pq.connect_dsn(self.native_dsn)
                            if opened_temp and self.pq.status(opened_temp) == CONNECTION_OK:
                                conn_to_use = opened_temp
                    if conn_to_use is not None:
                        try:
                            if self.pq.transaction_status(conn_to_use) in (
                                PQTRANS_INTRANS,
                                PQTRANS_INERROR,
                            ):
                                rb = self.pq.exec_simple(conn_to_use, "ROLLBACK")
                                if rb:
                                    observe(self.pq, rb)
                            res = self.pq.exec_simple(conn_to_use, sql)
                            if res:
                                observe(self.pq, res)
                        except Exception as err:
                            cleanup_errors.append(f"cleanup({sql}): {err}")
                if opened_temp:
                    self.pq.finish(opened_temp)
        finally:
            for conn, _side in reversed(self._connections):
                if id(conn) not in self._closed_ids:
                    self._closed_ids.add(id(conn))
                    try:
                        self.pq.finish(conn)
                    except Exception:
                        pass
            if cleanup_errors:
                self.record({"phase": "cleanup", "errors": cleanup_errors})
            self.write_evidence()
        return False

    def add_cleanup(self, sql: str, conn: Any | None = None) -> None:
        self._cleanup_sql.append((conn, sql))

    def close_conn(self, conn: Any) -> None:
        if conn and id(conn) not in self._closed_ids:
            self._closed_ids.add(id(conn))
            self.pq.finish(conn)

    def open_native(
        self,
        database: str | None = None,
        user: str | None = "root",
        password: str = "",
        extra_params: dict[str, str] | list[tuple[str, str]] | None = None,
        expect_ok: bool = True,
    ) -> Any:
        if password:
            self._redactions.add(password)
        keywords: list[str] = ["host", "port"]
        values: list[str] = ["127.0.0.1", str(self.port)]
        if user is not None:
            keywords.append("user")
            values.append(user)
        db_val = self.database if database is None else database
        if db_val is not None:
            keywords.append("dbname")
            values.append(db_val)
        if password:
            keywords.append("password")
            values.append(password)
        if extra_params:
            items = extra_params.items() if isinstance(extra_params, dict) else extra_params
            for k, v in items:
                keywords.append(str(k))
                values.append(str(v))
        conn = self.pq.connect_params(keywords, values, expand_dbname=0)
        ok = bool(conn) and self.pq.status(conn) == CONNECTION_OK
        if not expect_ok:
            if ok:
                self._connections.append((conn, "native"))
                raise AssertionError(
                    f"unexpected native connection success for user={user!r} db={db_val!r}"
                )
            diag = self.pq.error_message(conn) if conn else "libpq allocation failed"
            self.last_connect_error = diag
            if conn:
                self.pq.finish(conn)
            self.record(
                {
                    "side": "native",
                    "phase": "startup",
                    "rejected": True,
                    "user": user,
                    "database": db_val,
                    "diagnostic": diag,
                }
            )
            return None
        if not ok:
            diag = self.pq.error_message(conn) if conn else "libpq allocation failed"
            self.last_connect_error = diag
            if conn:
                self.pq.finish(conn)
            raise AssertionError(f"native connection failed: {diag}")
        self._connections.append((conn, "native"))
        self.record(
            {
                "side": "native",
                "phase": "startup",
                "authenticated": True,
                "user": self.pq.user(conn),
                "database": self.pq.db(conn),
                "protocol_version": self.pq.protocol_version(conn),
                "server_version": self.pq.server_version(conn),
                "backend_pid": self.pq.backend_pid(conn),
            }
        )
        return conn

    def open_reference(
        self,
        extra_params: dict[str, str] | list[tuple[str, str]] | None = None,
        expect_ok: bool = True,
    ) -> Any:
        if not self.reference_dsn:
            return None
        keywords: list[str] = ["dbname"]
        values: list[str] = [self.reference_dsn]
        if extra_params:
            items = extra_params.items() if isinstance(extra_params, dict) else extra_params
            for k, v in items:
                keywords.append(str(k))
                values.append(str(v))
        conn = self.pq.connect_params(keywords, values, expand_dbname=1)
        ok = bool(conn) and self.pq.status(conn) == CONNECTION_OK
        if not expect_ok:
            if ok:
                self._connections.append((conn, "reference"))
                raise AssertionError("unexpected reference connection success")
            diag = self.pq.error_message(conn) if conn else "libpq allocation failed"
            self.last_connect_error = diag
            if conn:
                self.pq.finish(conn)
            self.record(
                {
                    "side": "reference",
                    "phase": "startup",
                    "rejected": True,
                    "diagnostic": diag,
                }
            )
            return None
        if not ok:
            diag = self.pq.error_message(conn) if conn else "libpq allocation failed"
            self.last_connect_error = diag
            if conn:
                self.pq.finish(conn)
            raise AssertionError(f"reference connection failed: {diag}")
        self._connections.append((conn, "reference"))
        self.record(
            {
                "side": "reference",
                "phase": "startup",
                "authenticated": True,
                "protocol_version": self.pq.protocol_version(conn),
                "server_version": self.pq.server_version(conn),
                "backend_pid": self.pq.backend_pid(conn),
            }
        )
        return conn

    def raw_native(self, timeout: float = 5.0) -> RawPgWire:
        return RawPgWire("127.0.0.1", self.port, timeout=timeout)

    def exec_ok(self, conn: Any, sql: str, expected_status: int = PGRES_TUPLES_OK) -> dict[str, Any]:
        out = observe(self.pq, self.pq.exec_simple(conn, sql))
        assert out["status"] == expected_status, (sql, expected_status, out)
        return out

    def exec_cmd(self, conn: Any, sql: str) -> dict[str, Any]:
        out = observe(self.pq, self.pq.exec_simple(conn, sql))
        assert out["status"] in (PGRES_COMMAND_OK, PGRES_TUPLES_OK), (sql, out)
        return out

    def exec_err(
        self,
        conn: Any,
        sql: str,
        expected_sqlstates: str | list[str] | tuple[str, ...] | set[str] | None = None,
    ) -> dict[str, Any]:
        out = observe(self.pq, self.pq.exec_simple(conn, sql))
        assert out["status"] == PGRES_FATAL_ERROR, (sql, out)
        if expected_sqlstates is not None:
            if isinstance(expected_sqlstates, str):
                expected = {expected_sqlstates}
            else:
                expected = set(expected_sqlstates)
            assert out["errors"]["C"] in expected, (sql, expected, out)
        return out

    def run_four_directions(
        self,
        conn: Any,
        stmt_prefix: str,
        sql: str,
        param_oid: int,
        text_val: str | None,
        binary_val: bytes | None,
        expect_text: str | None,
        expect_binary: bytes | None,
    ) -> dict[str, Any]:
        param_types = [param_oid] if param_oid is not None else None
        prep = observe(self.pq, self.pq.prepare(conn, stmt_prefix, sql, param_types))
        assert prep["status"] == PGRES_COMMAND_OK, ("prepare failed", stmt_prefix, sql, prep)

        desc = observe(self.pq, self.pq.describe_prepared(conn, stmt_prefix))
        assert desc["status"] == PGRES_COMMAND_OK, (
            "describe_prepared failed",
            stmt_prefix,
            sql,
            desc,
        )
        assert len(desc["fields"]) >= 1, ("describe returned no columns", stmt_prefix, desc)

        cases = [
            ("text_to_text", 0, 0, text_val),
            ("text_to_binary", 0, 1, text_val),
            ("binary_to_text", 1, 0, binary_val),
            ("binary_to_binary", 1, 1, binary_val),
        ]
        results: dict[str, Any] = {}
        for label, pfmt, rfmt, pval in cases:
            if pval is None:
                pvals = [None]
                plens = [0]
            elif pfmt == 0:
                encoded = pval.encode("utf-8") if isinstance(pval, str) else bytes(pval)
                pvals = [encoded]
                plens = [len(encoded)]
            else:
                raw_b = bytes(pval)
                pvals = [raw_b]
                plens = [len(raw_b)]
            out = observe(
                self.pq,
                self.pq.exec_prepared(conn, stmt_prefix, pvals, plens, [pfmt], rfmt),
            )
            assert out["status"] == PGRES_TUPLES_OK, (label, sql, out)
            assert len(out["fields"]) == len(desc["fields"]), (
                label,
                out["fields"],
                desc["fields"],
            )
            for got_f, exp_f in zip(out["fields"], desc["fields"]):
                assert got_f["format"] == rfmt, (label, got_f, rfmt)
                for key in ("name", "oid", "size", "mod", "table", "attribute"):
                    assert got_f[key] == exp_f[key], (label, key, got_f, exp_f)
            assert len(out["rows"]) == 1 and len(out["rows"][0]) >= 1, (label, out)
            if rfmt == 0:
                if expect_text is None:
                    assert out["rows"][0][0] is None and out["rows_text"][0][0] is None, (
                        label,
                        out,
                    )
                else:
                    assert out["rows_text"][0][0] == expect_text, (
                        label,
                        expect_text,
                        out["rows_text"][0][0],
                        out,
                    )
            else:
                if expect_binary is None:
                    assert out["rows"][0][0] is None, (label, out)
                else:
                    assert out["rows"][0][0] == expect_binary.hex(), (
                        label,
                        expect_binary.hex(),
                        out["rows"][0][0],
                        out,
                    )
            results[label] = out

        summary = {
            "statement": stmt_prefix,
            "sql": sql,
            "param_oid": param_oid,
            "describe": desc,
            "directions": results,
        }
        self.record({"phase": "four_directions", "statement": stmt_prefix, "result": summary})
        return summary

    def record(self, entry: dict[str, Any]) -> None:
        clean = _sanitize_value(entry, tuple(self._redactions))
        self._evidence.append(clean)

    def write_evidence(self) -> None:
        evidence_dir = os.environ.get("PG16_EVIDENCE_DIR")
        if not evidence_dir:
            return
        out_dir = Path(evidence_dir)
        out_dir.mkdir(parents=True, exist_ok=True)
        payload = {
            "task_id": self.task_id,
            "libpq_version": self.pq.lib_version(),
            "has_reference": bool(self.reference_dsn),
            "entries": self._evidence,
        }
        (out_dir / f"{self.task_id}.json").write_text(
            json.dumps(payload, ensure_ascii=False, indent=2),
            encoding="utf-8",
        )


def main_args() -> tuple[int, str]:
    return (int(sys.argv[1]), sys.argv[2])
