# Copyright 2026 AsterSQL.
"""Task 28: Real external libpq bidirectional COPY differential test harness.

Uses real system libpq 18 (PQputCopyData / PQputCopyEnd / PQgetCopyData /
PQfreemem / PQexec / PQexecParams / PQprepare / PQdescribePrepared /
PQexecPrepared / PQsendQuery / PQgetResult) via ctypes against both AsterSQL
and a fixed PostgreSQL 18 reference instance (PG18_REFERENCE_DSN).
"""
from __future__ import annotations

import ctypes as c
import ctypes.util
import json
import os
from pathlib import Path
import signal
import struct
import sys
from typing import Any

sys.dont_write_bytecode = True

CONNECTION_OK = 0
CONNECTION_BAD = 1

PGRES_EMPTY_QUERY = 0
PGRES_COMMAND_OK = 1
PGRES_TUPLES_OK = 2
PGRES_COPY_OUT = 3
PGRES_COPY_IN = 4
PGRES_BAD_RESPONSE = 5
PGRES_NONFATAL_ERROR = 6
PGRES_FATAL_ERROR = 7
PGRES_COPY_BOTH = 8

PQTRANS_IDLE = 0
PQTRANS_ACTIVE = 1
PQTRANS_INTRANS = 2
PQTRANS_INERROR = 3
PQTRANS_UNKNOWN = 4

PGCOPY_SIGNATURE = b"PGCOPY\n\xff\r\n\x00"
PGCOPY_HEADER = PGCOPY_SIGNATURE + struct.pack("!ii", 0, 0)
PGCOPY_TRAILER = struct.pack("!h", -1)

PROTOCOLS: list[tuple[str, int]] = [
    ("3.0", 30000),
    ("3.2", 30002),
]

S0_IN_ROWS: list[list[str | None]] = [["90", "base", "7"]]
S0_OUT_ROWS: list[list[str | None]] = [
    ["1", None],
    ["2", ""],
    ["3", "é"],
    ["4", 'a\tb,c"d\\e\rf\ng'],
    ["5", "\\N"],
]

_SENSITIVE_KEY_TOKENS = (
    "password",
    "secret",
    "cancel_key",
    "dsn",
    "auth_data",
    "scram",
)


def _to_bytes(val: str | bytes) -> bytes:
    if isinstance(val, bytes):
        return val
    return val.encode("utf-8")


def _decode_cstr(raw: bytes | None) -> str:
    if not raw:
        return ""
    return raw.decode("utf-8", errors="replace")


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


def resolve_libpq_path() -> str:
    lib_path = os.environ.get("PG_LIBPQ_LIBRARY")
    if lib_path:
        return lib_path
    if sys.platform == "darwin":
        homebrew = "/opt/homebrew/opt/libpq/lib/libpq.dylib"
        if os.path.exists(homebrew):
            return homebrew
    found = ctypes.util.find_library("pq")
    assert found, "real libpq 18 library is required; set PG_LIBPQ_LIBRARY"
    return found


def build_pgcopy_binary(rows: list[list[tuple[str, Any]]]) -> bytes:
    """Build a canonical PostgreSQL binary COPY payload (header + tuples + trailer)."""
    out = bytearray(PGCOPY_HEADER)
    for row in rows:
        out.extend(struct.pack("!h", len(row)))
        for kind, val in row:
            if val is None:
                out.extend(struct.pack("!i", -1))
            elif kind == "int4":
                raw = struct.pack("!i", int(val))
                out.extend(struct.pack("!i", len(raw)))
                out.extend(raw)
            elif kind == "text":
                raw = str(val).encode("utf-8")
                out.extend(struct.pack("!i", len(raw)))
                out.extend(raw)
            else:
                raise ValueError(f"unsupported binary COPY column kind: {kind!r}")
    out.extend(PGCOPY_TRAILER)
    return bytes(out)


def parse_pgcopy_binary(payload: bytes, col_kinds: list[str]) -> list[list[str | None]]:
    """Independently parse and strictly validate a PostgreSQL binary COPY stream."""
    assert len(payload) >= 21, f"binary COPY payload too short: {len(payload)}"
    assert payload[:11] == PGCOPY_SIGNATURE, f"bad PGCOPY signature: {payload[:11]!r}"
    flags, ext_len = struct.unpack_from("!ii", payload, 11)
    assert flags == 0, f"unexpected binary COPY flags: {flags}"
    assert ext_len == 0, f"unexpected binary COPY extension length: {ext_len}"
    pos = 19 + ext_len
    rows: list[list[str | None]] = []
    while True:
        assert pos + 2 <= len(payload), f"truncated tuple header at offset {pos}"
        (ncols,) = struct.unpack_from("!h", payload, pos)
        pos += 2
        if ncols == -1:
            assert pos == len(payload), (
                f"unexpected trailing bytes after binary COPY trailer: {len(payload) - pos}"
            )
            return rows
        assert ncols == len(col_kinds), (
            f"binary tuple column count mismatch: got {ncols}, expected {len(col_kinds)}"
        )
        row: list[str | None] = []
        for kind in col_kinds:
            assert pos + 4 <= len(payload), f"truncated field length at offset {pos}"
            (flen,) = struct.unpack_from("!i", payload, pos)
            pos += 4
            if flen == -1:
                row.append(None)
                continue
            assert flen >= 0 and pos + flen <= len(payload), (
                f"invalid field length {flen} at offset {pos} (payload={len(payload)})"
            )
            raw = payload[pos : pos + flen]
            pos += flen
            if kind == "int4":
                assert flen == 4, f"int4 binary field must be 4 bytes, got {flen}"
                (ival,) = struct.unpack("!i", raw)
                row.append(str(ival))
            elif kind == "text":
                row.append(raw.decode("utf-8"))
            else:
                raise ValueError(f"unsupported binary COPY column kind: {kind!r}")
        rows.append(row)


def parse_pgcopy_text_rows(
    payload: bytes, delimiter: str = "\t", null_str: str = "\\N"
) -> list[list[str | None]]:
    """Independently decode PostgreSQL COPY text format rows."""
    text = payload.decode("utf-8")
    if not text:
        return []
    assert text.endswith("\n"), f"COPY text payload did not end with newline: {text!r}"
    rows: list[list[str | None]] = []
    for line in text[:-1].split("\n"):
        raw_fields = line.split(delimiter)
        row: list[str | None] = []
        for raw_field in raw_fields:
            if raw_field == null_str:
                row.append(None)
                continue
            buf: list[str] = []
            idx = 0
            n = len(raw_field)
            while idx < n:
                ch = raw_field[idx]
                if ch == "\\" and idx + 1 < n:
                    nxt = raw_field[idx + 1]
                    if nxt == "t":
                        buf.append("\t")
                    elif nxt == "n":
                        buf.append("\n")
                    elif nxt == "r":
                        buf.append("\r")
                    elif nxt == "b":
                        buf.append("\b")
                    elif nxt == "f":
                        buf.append("\f")
                    elif nxt == "v":
                        buf.append("\v")
                    elif nxt == "\\":
                        buf.append("\\")
                    else:
                        buf.append(nxt)
                    idx += 2
                else:
                    buf.append(ch)
                    idx += 1
            row.append("".join(buf))
        rows.append(row)
    return rows


def parse_pgcopy_csv_rows(
    payload: bytes, has_header: bool = False
) -> tuple[list[str] | None, list[list[str | None]]]:
    """Independently decode PostgreSQL COPY CSV format rows (preserving NULL vs '')."""
    text = payload.decode("utf-8")
    if not text:
        return (None, [])

    # Distinguish unquoted empty (SQL NULL in default CSV) from quoted "" (empty string).
    rows: list[list[str | None]] = []
    row: list[str | None] = []
    field: list[str] = []
    in_quotes = False
    was_quoted = False
    idx = 0
    n = len(text)
    while idx < n:
        ch = text[idx]
        if in_quotes:
            if ch == '"':
                if idx + 1 < n and text[idx + 1] == '"':
                    field.append('"')
                    idx += 2
                else:
                    in_quotes = False
                    idx += 1
            else:
                field.append(ch)
                idx += 1
        else:
            if ch == '"' and not field and not was_quoted:
                in_quotes = True
                was_quoted = True
                idx += 1
            elif ch == ",":
                val = "".join(field)
                row.append(None if (not was_quoted and val == "") else val)
                field = []
                was_quoted = False
                idx += 1
            elif ch == "\n":
                val = "".join(field)
                row.append(None if (not was_quoted and val == "") else val)
                rows.append(row)
                row = []
                field = []
                was_quoted = False
                idx += 1
            elif ch == "\r" and idx + 1 < n and text[idx + 1] == "\n":
                val = "".join(field)
                row.append(None if (not was_quoted and val == "") else val)
                rows.append(row)
                row = []
                field = []
                was_quoted = False
                idx += 2
            else:
                field.append(ch)
                idx += 1
    assert not in_quotes, "unclosed quote in CSV COPY OUT payload"
    assert not row and not field, "trailing unterminated row in CSV COPY OUT payload"
    if has_header:
        assert rows, "expected CSV header row"
        header = [c_val if c_val is not None else "" for c_val in rows[0]]
        return (header, rows[1:])
    return (None, rows)


def split_chunks(data: bytes, sizes: list[int]) -> list[bytes]:
    """Split payload into deterministic arbitrary chunk sizes (including 0-byte chunks)."""
    chunks: list[bytes] = []
    pos = 0
    size_idx = 0
    while pos < len(data):
        sz = sizes[size_idx % len(sizes)]
        size_idx += 1
        if sz == 0:
            chunks.append(b"")
            continue
        chunks.append(data[pos : pos + sz])
        pos += sz
    return chunks


class LibpqCopyClient:
    """Thin ctypes wrapper over real system libpq 18 with COPY IN/OUT bindings."""

    def __init__(self, library_path: str | None = None) -> None:
        lib_path = library_path or resolve_libpq_path()
        self.library_path = lib_path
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

        bind("PQconnectdbParams", p, c.POINTER(s), c.POINTER(s), i)
        bind("PQstatus", i, p)
        bind("PQfinish", None, p)
        bind("PQerrorMessage", s, p)
        bind("PQlibVersion", i)
        bind("PQserverVersion", i, p)
        bind("PQprotocolVersion", i, p)
        bind("PQfullProtocolVersion", i, p)
        bind("PQtransactionStatus", i, p)
        bind("PQparameterStatus", s, p, s)
        bind("PQbackendPID", i, p)
        bind("PQdb", s, p)
        bind("PQuser", s, p)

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
        bind("PQsendQuery", i, p, s)
        bind("PQgetResult", p, p)

        # Real libpq COPY IN / COPY OUT APIs
        bind("PQputCopyData", i, p, p, i)
        bind("PQputCopyEnd", i, p, s)
        bind("PQgetCopyData", i, p, c.POINTER(p), i)
        bind("PQfreemem", None, p)

        bind("PQresultStatus", i, p)
        bind("PQresultErrorField", s, p, i)
        bind("PQresultErrorMessage", s, p)
        bind("PQcmdStatus", s, p)
        bind("PQcmdTuples", s, p)
        bind("PQbinaryTuples", i, p)
        bind("PQnfields", i, p)
        bind("PQntuples", i, p)
        bind("PQnparams", i, p)
        bind("PQfname", s, p, i)
        bind("PQftype", u, p, i)
        bind("PQfsize", i, p, i)
        bind("PQfmod", i, p, i)
        bind("PQfformat", i, p, i)
        bind("PQgetvalue", p, p, i, i)
        bind("PQgetlength", i, p, i, i)
        bind("PQgetisnull", i, p, i, i)
        bind("PQclear", None, p)

        ver = int(self.PQlibVersion())
        assert ver >= 180000, f"libpq 18+ required for protocol 3.2; got {ver}"
        self.lib_version = ver

    def connect_params(
        self,
        keywords: list[str | bytes],
        values: list[str | bytes],
        expand_dbname: int = 1,
    ) -> Any:
        assert len(keywords) == len(values)
        n = len(keywords)
        k_arr = (c.c_char_p * (n + 1))(*[_to_bytes(k) for k in keywords], None)
        v_arr = (c.c_char_p * (n + 1))(*[_to_bytes(v) for v in values], None)
        return self.PQconnectdbParams(k_arr, v_arr, int(expand_dbname))

    def finish(self, conn: Any) -> None:
        if conn:
            self.PQfinish(conn)

    def status(self, conn: Any) -> int:
        return int(self.PQstatus(conn))

    def error_message(self, conn: Any) -> str:
        return _decode_cstr(self.PQerrorMessage(conn))

    def full_protocol_version(self, conn: Any) -> int:
        return int(self.PQfullProtocolVersion(conn))

    def server_version(self, conn: Any) -> int:
        return int(self.PQserverVersion(conn))

    def transaction_status(self, conn: Any) -> int:
        return int(self.PQtransactionStatus(conn))

    def parameter_status(self, conn: Any, name: str) -> str | None:
        raw = self.PQparameterStatus(conn, _to_bytes(name))
        if raw is None:
            return None
        return raw.decode("utf-8", errors="replace")

    def observe_result(self, result: Any, clear: bool = True) -> dict[str, Any]:
        assert result, "libpq returned NULL PGresult"
        try:
            st = int(self.PQresultStatus(result))
            ncols = int(self.PQnfields(result))
            nrows = int(self.PQntuples(result))
            nparams = int(self.PQnparams(result))
            binary_tuples = int(self.PQbinaryTuples(result))
            fields: list[dict[str, Any]] = []
            for col in range(ncols):
                fields.append(
                    {
                        "name": _decode_cstr(self.PQfname(result, col)),
                        "oid": int(self.PQftype(result, col)),
                        "size": int(self.PQfsize(result, col)),
                        "mod": int(self.PQfmod(result, col)),
                        "format": int(self.PQfformat(result, col)),
                    }
                )
            rows_text: list[list[str | None]] = []
            for r in range(nrows):
                row: list[str | None] = []
                for col in range(ncols):
                    if self.PQgetisnull(result, r, col):
                        row.append(None)
                    else:
                        nbytes = int(self.PQgetlength(result, r, col))
                        if nbytes == 0:
                            raw = b""
                        else:
                            ptr = self.PQgetvalue(result, r, col)
                            raw = c.string_at(ptr, nbytes)
                        row.append(raw.decode("utf-8", errors="replace"))
                rows_text.append(row)
            errors = {
                ch: _decode_cstr(self.PQresultErrorField(result, ord(ch)))
                for ch in "SVCMDHP"
            }
            return {
                "status": st,
                "binary_tuples": binary_tuples,
                "nfields": ncols,
                "ntuples": nrows,
                "nparams": nparams,
                "fields": fields,
                "rows_text": rows_text,
                "command": _decode_cstr(self.PQcmdStatus(result)),
                "cmd_tuples": _decode_cstr(self.PQcmdTuples(result)),
                "errors": errors,
            }
        finally:
            if clear:
                self.PQclear(result)

    def exec_simple(self, conn: Any, sql: str) -> dict[str, Any]:
        return self.observe_result(self.PQexec(conn, _to_bytes(sql)))

    def exec_params_zero(self, conn: Any, sql: str, result_format: int = 0) -> dict[str, Any]:
        res = self.PQexecParams(
            conn, _to_bytes(sql), 0, None, None, None, None, int(result_format)
        )
        return self.observe_result(res)

    def exec_params_text(
        self,
        conn: Any,
        sql: str,
        param_oids: list[int],
        param_values: list[str | None],
    ) -> dict[str, Any]:
        n = len(param_values)
        assert len(param_oids) == n
        type_arr = (c.c_uint * n)(*[int(oid) for oid in param_oids])
        val_ptrs = (c.c_void_p * n)()
        len_arr = (c.c_int * n)()
        fmt_arr = (c.c_int * n)(*([0] * n))
        keepalive: list[Any] = []
        for idx, val in enumerate(param_values):
            if val is None:
                val_ptrs[idx] = None
                len_arr[idx] = 0
            else:
                raw = val.encode("utf-8")
                buf = c.create_string_buffer(raw, len(raw) + 1)
                keepalive.append(buf)
                val_ptrs[idx] = c.addressof(buf)
                len_arr[idx] = len(raw)
        try:
            res = self.PQexecParams(
                conn, _to_bytes(sql), n, type_arr, val_ptrs, len_arr, fmt_arr, 0
            )
            return self.observe_result(res)
        finally:
            del keepalive

    def prepare_zero(self, conn: Any, name: str, sql: str) -> dict[str, Any]:
        return self.observe_result(self.PQprepare(conn, _to_bytes(name), _to_bytes(sql), 0, None))

    def describe_prepared(self, conn: Any, name: str) -> dict[str, Any]:
        return self.observe_result(self.PQdescribePrepared(conn, _to_bytes(name)))

    def exec_prepared_zero(self, conn: Any, name: str, result_format: int = 0) -> dict[str, Any]:
        res = self.PQexecPrepared(
            conn, _to_bytes(name), 0, None, None, None, int(result_format)
        )
        return self.observe_result(res)

    def put_copy_data(self, conn: Any, chunk: bytes) -> int:
        if len(chunk) == 0:
            buf = c.create_string_buffer(0)
        else:
            buf = c.create_string_buffer(chunk, len(chunk))
        return int(self.PQputCopyData(conn, c.addressof(buf), len(chunk)))

    def put_copy_end(self, conn: Any, errormsg: str | None = None) -> int:
        err_bytes = None if errormsg is None else _to_bytes(errormsg)
        return int(self.PQputCopyEnd(conn, err_bytes))

    def get_copy_data_all(self, conn: Any) -> tuple[list[bytes], int]:
        chunks: list[bytes] = []
        while True:
            buf_ptr = c.c_void_p()
            rc = int(self.PQgetCopyData(conn, c.byref(buf_ptr), 0))
            try:
                if rc > 0:
                    assert buf_ptr.value, "PQgetCopyData returned >0 with NULL pointer"
                    chunks.append(c.string_at(buf_ptr.value, rc))
                elif rc == -1:
                    return (chunks, -1)
                elif rc == -2:
                    return (chunks, -2)
                else:
                    raise AssertionError(f"unexpected PQgetCopyData blocking return {rc}")
            finally:
                if buf_ptr.value:
                    self.PQfreemem(buf_ptr.value)

    def drain_results(self, conn: Any) -> list[dict[str, Any]]:
        results: list[dict[str, Any]] = []
        while True:
            res = self.PQgetResult(conn)
            if not res:
                return results
            results.append(self.observe_result(res))

    def run_copy_in(
        self,
        conn: Any,
        sql: str,
        chunks: list[bytes],
        errormsg: str | None = None,
        mode: str = "simple",
        stmt_name: str | None = None,
        result_format: int = 0,
    ) -> dict[str, Any]:
        describe_obs: dict[str, Any] | None = None
        if mode == "simple":
            init = self.exec_simple(conn, sql)
        elif mode == "params":
            init = self.exec_params_zero(conn, sql, result_format=result_format)
        elif mode == "prepared":
            assert stmt_name, "stmt_name required for prepared mode"
            prep = self.prepare_zero(conn, stmt_name, sql)
            if prep["status"] != PGRES_COMMAND_OK:
                return {
                    "phase": "prepare",
                    "mode": mode,
                    "initial": prep,
                    "final": prep,
                    "tx_status": self.transaction_status(conn),
                }
            describe_obs = self.describe_prepared(conn, stmt_name)
            assert describe_obs["status"] == PGRES_COMMAND_OK, ("describe failed", describe_obs)
            assert describe_obs["nparams"] == 0, ("COPY prepare params", describe_obs)
            assert describe_obs["nfields"] == 0, ("COPY prepare fields", describe_obs)
            init = self.exec_prepared_zero(conn, stmt_name, result_format=result_format)
        else:
            raise ValueError(f"unsupported mode: {mode!r}")

        if init["status"] != PGRES_COPY_IN:
            return {
                "phase": "pre_G",
                "mode": mode,
                "describe": describe_obs,
                "initial": init,
                "final": init,
                "tx_status": self.transaction_status(conn),
            }

        g_header = {
            "binary": init["binary_tuples"],
            "nfields": init["nfields"],
            "formats": [f["format"] for f in init["fields"]],
        }
        total_sent = 0
        for chunk in chunks:
            rc = self.put_copy_data(conn, chunk)
            assert rc == 1, (
                f"PQputCopyData failed (rc={rc}): {self.error_message(conn)}"
            )
            total_sent += len(chunk)
        end_rc = self.put_copy_end(conn, errormsg)
        assert end_rc == 1, f"PQputCopyEnd failed (rc={end_rc}): {self.error_message(conn)}"
        finals = self.drain_results(conn)
        assert len(finals) == 1, (
            f"expected exactly 1 final PGresult after single-stmt COPY IN, got {len(finals)}: {finals}"
        )
        return {
            "phase": "post_G",
            "mode": mode,
            "describe": describe_obs,
            "g_header": g_header,
            "chunk_count": len(chunks),
            "sent_bytes": total_sent,
            "final": finals[0],
            "tx_status": self.transaction_status(conn),
        }

    def run_copy_out(
        self,
        conn: Any,
        sql: str,
        mode: str = "simple",
        stmt_name: str | None = None,
        result_format: int = 0,
    ) -> dict[str, Any]:
        describe_obs: dict[str, Any] | None = None
        if mode == "simple":
            init = self.exec_simple(conn, sql)
        elif mode == "params":
            init = self.exec_params_zero(conn, sql, result_format=result_format)
        elif mode == "prepared":
            assert stmt_name, "stmt_name required for prepared mode"
            prep = self.prepare_zero(conn, stmt_name, sql)
            if prep["status"] != PGRES_COMMAND_OK:
                return {
                    "phase": "prepare",
                    "mode": mode,
                    "initial": prep,
                    "final": prep,
                    "payload": b"",
                    "tx_status": self.transaction_status(conn),
                }
            describe_obs = self.describe_prepared(conn, stmt_name)
            assert describe_obs["status"] == PGRES_COMMAND_OK, ("describe failed", describe_obs)
            assert describe_obs["nparams"] == 0, ("COPY prepare params", describe_obs)
            assert describe_obs["nfields"] == 0, ("COPY prepare fields", describe_obs)
            init = self.exec_prepared_zero(conn, stmt_name, result_format=result_format)
        else:
            raise ValueError(f"unsupported mode: {mode!r}")

        if init["status"] != PGRES_COPY_OUT:
            return {
                "phase": "pre_H",
                "mode": mode,
                "describe": describe_obs,
                "initial": init,
                "final": init,
                "payload": b"",
                "chunks": [],
                "tx_status": self.transaction_status(conn),
            }

        h_header = {
            "binary": init["binary_tuples"],
            "nfields": init["nfields"],
            "formats": [f["format"] for f in init["fields"]],
        }
        chunks, eof_rc = self.get_copy_data_all(conn)
        finals = self.drain_results(conn)
        assert len(finals) == 1, (
            f"expected exactly 1 final PGresult after single-stmt COPY OUT, got {len(finals)}: {finals}"
        )
        payload = b"".join(chunks)
        return {
            "phase": "post_H",
            "mode": mode,
            "describe": describe_obs,
            "h_header": h_header,
            "eof_rc": eof_rc,
            "chunk_count": len(chunks),
            "received_bytes": len(payload),
            "chunks": chunks,
            "payload": payload,
            "final": finals[0],
            "tx_status": self.transaction_status(conn),
        }

    def run_multi_stmt_copy(
        self,
        conn: Any,
        sql: str,
        copy_in_chunks: list[bytes] | None = None,
        copy_in_errormsg: str | None = None,
    ) -> dict[str, Any]:
        ok = int(self.PQsendQuery(conn, _to_bytes(sql)))
        assert ok == 1, f"PQsendQuery failed: {self.error_message(conn)}"
        steps: list[dict[str, Any]] = []
        copy_out_payloads: list[bytes] = []
        while True:
            res = self.PQgetResult(conn)
            if not res:
                break
            obs = self.observe_result(res)
            st = obs["status"]
            if st == PGRES_COPY_IN:
                steps.append(
                    {
                        "kind": "copy_in",
                        "g_header": {
                            "binary": obs["binary_tuples"],
                            "nfields": obs["nfields"],
                            "formats": [f["format"] for f in obs["fields"]],
                        },
                    }
                )
                for chunk in (copy_in_chunks or []):
                    assert self.put_copy_data(conn, chunk) == 1, self.error_message(conn)
                assert self.put_copy_end(conn, copy_in_errormsg) == 1, self.error_message(conn)
            elif st == PGRES_COPY_OUT:
                chunks, eof_rc = self.get_copy_data_all(conn)
                payload = b"".join(chunks)
                copy_out_payloads.append(payload)
                steps.append(
                    {
                        "kind": "copy_out",
                        "h_header": {
                            "binary": obs["binary_tuples"],
                            "nfields": obs["nfields"],
                            "formats": [f["format"] for f in obs["fields"]],
                        },
                        "eof_rc": eof_rc,
                        "received_bytes": len(payload),
                    }
                )
            else:
                steps.append({"kind": "result", "result": obs})
        return {
            "steps": steps,
            "copy_out_payloads": copy_out_payloads,
            "tx_status": self.transaction_status(conn),
        }


class DualCopyHarness:
    """Manages AsterSQL + PG18 reference connections, checkpoints, cleanup, and evidence."""

    def __init__(
        self,
        pg_port: int,
        database: str,
        evidence_dir: Path,
        in_table: str,
        out_table: str,
        mirror_table: str,
    ) -> None:
        self.pg_port = int(pg_port)
        self.database = database
        self.evidence_dir = evidence_dir
        self.in_table = in_table
        self.out_table = out_table
        self.mirror_table = mirror_table
        self.reference_dsn = os.environ.get("PG18_REFERENCE_DSN", "")
        assert self.reference_dsn, "PG18_REFERENCE_DSN is required (no skip)"

        self.pq = LibpqCopyClient()
        self._connections: list[tuple[str, Any]] = []
        self._closed: set[int] = set()
        self._redactions = (self.reference_dsn,)
        self._scenarios: list[dict[str, Any]] = []
        self._checkpoints: list[str] = []
        self._versions: dict[str, Any] = {}
        self._prepared_counter = 0

        def _on_signal(signum: int, _frame: Any) -> None:
            raise SystemExit(128 + signum)

        signal.signal(signal.SIGTERM, _on_signal)
        signal.signal(signal.SIGINT, _on_signal)

    def next_stmt_name(self, prefix: str) -> str:
        self._prepared_counter += 1
        return f"cp28_{prefix}_{self._prepared_counter}"

    def open_conn(self, side: str, proto_label: str, expected_full_proto: int) -> Any:
        if side == "native":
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
                str(self.pg_port),
                "root",
                self.database,
                "disable",
                "disable",
                "10",
                "UTF8",
                proto_label,
                proto_label,
            ]
            conn = self.pq.connect_params(keywords, values, expand_dbname=0)
        elif side == "reference":
            keywords = [
                "dbname",
                "client_encoding",
                "min_protocol_version",
                "max_protocol_version",
            ]
            values = [
                self.reference_dsn,
                "UTF8",
                proto_label,
                proto_label,
            ]
            conn = self.pq.connect_params(keywords, values, expand_dbname=1)
        else:
            raise ValueError(f"unknown side: {side!r}")

        assert conn, f"{side} libpq connection allocation failed"
        if self.pq.status(conn) != CONNECTION_OK:
            msg = _sanitize_value(self.pq.error_message(conn), self._redactions)
            self.pq.finish(conn)
            raise AssertionError(f"{side} connection failed ({proto_label}): {msg}")
        self._connections.append((side, conn))

        actual_proto = self.pq.full_protocol_version(conn)
        assert actual_proto == expected_full_proto, (
            side,
            proto_label,
            actual_proto,
            expected_full_proto,
        )
        # Normalize deterministic session environment on both sides.
        for set_sql in (
            "SET client_encoding = 'UTF8'",
            "SET TimeZone = 'UTC'",
            "SET DateStyle = 'ISO, MDY'",
        ):
            res = self.pq.exec_simple(conn, set_sql)
            assert res["status"] == PGRES_COMMAND_OK, (side, set_sql, res)
        assert self.pq.parameter_status(conn, "client_encoding") == "UTF8", side
        assert self.pq.parameter_status(conn, "TimeZone") == "UTC", side
        assert self.pq.parameter_status(conn, "DateStyle") == "ISO, MDY", side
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

    def setup_fixtures(self, conn_nat: Any, conn_ref: Any) -> None:
        ddl_list = [
            f"DROP TABLE IF EXISTS public.{self.in_table}",
            f"DROP TABLE IF EXISTS public.{self.out_table}",
            f"DROP TABLE IF EXISTS public.{self.mirror_table}",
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
        ]
        insert_out_sql = f"INSERT INTO public.{self.out_table} VALUES ($1, $2)"
        for conn in (conn_nat, conn_ref):
            for sql in ddl_list:
                self.exec_ok(conn, sql, PGRES_COMMAND_OK)
            for row_id, row_v in S0_OUT_ROWS:
                ins = self.pq.exec_params_text(conn, insert_out_sql, [23, 25], [row_id, row_v])
                assert ins["status"] == PGRES_COMMAND_OK, (insert_out_sql, row_id, ins)
            assert self.pq.transaction_status(conn) == PQTRANS_IDLE

        # Verify S0 baseline & column metadata (oid, size, mod) match identically.
        in_nat = self.query_in_table(conn_nat)
        in_ref = self.query_in_table(conn_ref)
        assert in_nat["rows_text"] == S0_IN_ROWS, in_nat
        assert in_ref["rows_text"] == S0_IN_ROWS, in_ref
        assert [(f["oid"], f["size"], f["mod"]) for f in in_nat["fields"]] == [
            (f["oid"], f["size"], f["mod"]) for f in in_ref["fields"]
        ], (in_nat["fields"], in_ref["fields"])

        out_nat = self.query_out_table(conn_nat)
        out_ref = self.query_out_table(conn_ref)
        assert out_nat["rows_text"] == S0_OUT_ROWS, out_nat
        assert out_ref["rows_text"] == S0_OUT_ROWS, out_ref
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
        nat_param = self.pq.parameter_status(conn_nat, "server_version")

        ref_num = self.pq.server_version(conn_ref)
        ref_str = self.exec_ok(conn_ref, "SHOW server_version", PGRES_TUPLES_OK)["rows_text"][0][0]
        ref_param = self.pq.parameter_status(conn_ref, "server_version")

        assert ref_num >= 180000 and ref_num < 190000, (
            f"PG18_REFERENCE_DSN must be PostgreSQL 18.x, got server_version_num={ref_num} ({ref_str})"
        )
        ref_major = ref_num // 10000
        ref_minor = ref_num % 100
        is_18_4 = ref_num == 180004
        is_18_6 = ref_num == 180006
        unverified_items: list[str] = []
        if not is_18_6:
            unverified_items.append(
                f"exact PG 18.6 reference build not present (differential ran against PG {ref_major}.{ref_minor})"
            )
        versions = {
            "libpq_version": self.pq.lib_version,
            "native_server_version_num": nat_num,
            "native_server_version": nat_str,
            "native_server_version_param": nat_param,
            "reference_server_version_num": ref_num,
            "reference_server_version": ref_str,
            "reference_server_version_param": ref_param,
            "reference_major": ref_major,
            "reference_minor": ref_minor,
            "reference_is_18_4": is_18_4,
            "reference_is_18_6": is_18_6,
            "exact_18_6_verified": is_18_6,
            "unverified_items": unverified_items,
        }
        self._versions = versions
        return versions

    def cleanup_all(self) -> list[str]:
        cleanup_errors: list[str] = []
        # 1. Rollback any live transaction on every open connection.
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
                    opened_temp = self.open_conn(side, "3.0", 30000)
                    target = opened_temp
                if target is not None:
                    if self.pq.transaction_status(target) in (PQTRANS_INTRANS, PQTRANS_INERROR):
                        self.pq.exec_simple(target, "ROLLBACK")
                    for tbl in (self.in_table, self.out_table, self.mirror_table):
                        res = self.pq.exec_simple(target, f"DROP TABLE IF EXISTS public.{tbl}")
                        if res["status"] != PGRES_COMMAND_OK:
                            cleanup_errors.append(f"drop({side}, {tbl}): {res}")
            except Exception as exc:
                cleanup_errors.append(f"cleanup({side}): {exc}")
            finally:
                if opened_temp is not None:
                    self.close_conn(opened_temp)

        # 3. Close all remaining connections cleanly.
        for _side, conn in reversed(self._connections):
            if id(conn) not in self._closed:
                self._closed.add(id(conn))
                try:
                    self.pq.finish(conn)
                except Exception as exc:
                    cleanup_errors.append(f"finish: {exc}")
        return [_sanitize_value(err, self._redactions) for err in cleanup_errors]

    def write_evidence(self, cleanup_errors: list[str]) -> None:
        self.evidence_dir.mkdir(parents=True, exist_ok=True)
        unique_ids = sorted({s["id"] for s in self._scenarios})
        summary = _sanitize_value(
            {
                "task": "pg_copy_28",
                "versions": self._versions,
                "protocols": [p[0] for p in PROTOCOLS],
                "passed": len(self._scenarios),
                "unique": len(unique_ids),
                "checkpoints": self._checkpoints,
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


def assert_copy_in_match(
    nat: dict[str, Any],
    ref: dict[str, Any],
    expected_g: dict[str, Any],
    expected_command: str,
    expected_tuples: str,
    expected_tx: int,
    label: str,
) -> None:
    for side, obs in (("native", nat), ("reference", ref)):
        assert obs["phase"] == "post_G", (label, side, obs)
        assert obs["g_header"] == expected_g, (label, side, obs["g_header"], expected_g)
        assert obs["final"]["status"] == PGRES_COMMAND_OK, (label, side, obs["final"])
        assert obs["final"]["command"] == expected_command, (label, side, obs["final"])
        assert obs["final"]["cmd_tuples"] == expected_tuples, (label, side, obs["final"])
        assert obs["tx_status"] == expected_tx, (label, side, obs["tx_status"], expected_tx)


def assert_copy_out_match(
    nat: dict[str, Any],
    ref: dict[str, Any],
    expected_h: dict[str, Any],
    expected_command: str,
    expected_tuples: str,
    expected_tx: int,
    label: str,
    exact_bytes: bool = True,
) -> None:
    for side, obs in (("native", nat), ("reference", ref)):
        assert obs["phase"] == "post_H", (label, side, obs)
        assert obs["h_header"] == expected_h, (label, side, obs["h_header"], expected_h)
        assert obs["eof_rc"] == -1, (label, side, obs["eof_rc"])
        assert obs["final"]["status"] == PGRES_COMMAND_OK, (label, side, obs["final"])
        assert obs["final"]["command"] == expected_command, (label, side, obs["final"])
        assert obs["final"]["cmd_tuples"] == expected_tuples, (label, side, obs["final"])
        assert obs["tx_status"] == expected_tx, (label, side, obs["tx_status"], expected_tx)
    if exact_bytes:
        assert nat["payload"] == ref["payload"], (
            label,
            "COPY OUT byte stream mismatch",
            nat["payload"],
            ref["payload"],
        )


def assert_copy_error_match(
    nat: dict[str, Any],
    ref: dict[str, Any],
    expected_sqlstate: str,
    expected_tx: int,
    label: str,
) -> None:
    for side, obs in (("native", nat), ("reference", ref)):
        assert obs["final"]["status"] == PGRES_FATAL_ERROR, (label, side, obs)
        got_state = obs["final"]["errors"]["C"]
        assert got_state == expected_sqlstate, (
            label,
            side,
            f"expected SQLSTATE {expected_sqlstate}, got {got_state}",
            obs["final"]["errors"],
        )
        assert obs["tx_status"] == expected_tx, (label, side, obs["tx_status"], expected_tx)


def run_protocol_suite(
    h: DualCopyHarness, proto_label: str, expected_full_proto: int
) -> None:
    a_nat = h.open_conn("native", proto_label, expected_full_proto)
    b_nat = h.open_conn("native", proto_label, expected_full_proto)
    a_ref = h.open_conn("reference", proto_label, expected_full_proto)
    b_ref = h.open_conn("reference", proto_label, expected_full_proto)

    try:
        if not h._versions:
            h.collect_versions(a_nat, a_ref)

        h.setup_fixtures(a_nat, a_ref)
        h.mysql_checkpoint(f"baseline_{proto_label}")

        text_g3 = {"binary": 0, "nfields": 3, "formats": [0, 0, 0]}
        text_g2 = {"binary": 0, "nfields": 2, "formats": [0, 0]}
        bin_g3 = {"binary": 1, "nfields": 3, "formats": [1, 1, 1]}
        bin_g2 = {"binary": 1, "nfields": 2, "formats": [1, 1]}
        text_h2 = {"binary": 0, "nfields": 2, "formats": [0, 0]}
        bin_h2 = {"binary": 1, "nfields": 2, "formats": [1, 1]}

        # ------------------------------------------------------------------
        # 1. COPY IN text: Simple Query, chunked UTF-8/escapes/empty chunks,
        #    NULL/empty/multibyte, plus column-subset DEFAULT n=7.
        # ------------------------------------------------------------------
        text_stream = (
            b"1\t\\N\t10\n"
            b"2\t\t20\n"
            + "3\té\t30\n".encode("utf-8")
        )
        # Split specifically mid-`\N` and mid-UTF-8 (`\xc3` / `\xa9`) with empty chunk.
        text_chunks = [
            b"1\t\\",
            b"",
            b"N\t10\n2\t\t20\n3\t\xc3",
            b"\xa9\t30\n",
        ]
        sql_in_text = f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT text)"
        nat_res = h.pq.run_copy_in(a_nat, sql_in_text, text_chunks, mode="simple")
        ref_res = h.pq.run_copy_in(a_ref, sql_in_text, text_chunks, mode="simple")
        assert_copy_in_match(
            nat_res, ref_res, text_g3, "COPY 3", "3", PQTRANS_IDLE, f"{proto_label}/in_text"
        )
        sql_in_default = f"COPY public.{h.in_table} (id, v) FROM STDIN WITH (FORMAT text)"
        nat_def = h.pq.run_copy_in(a_nat, sql_in_default, [b"4\tdefault\n"], mode="simple")
        ref_def = h.pq.run_copy_in(a_ref, sql_in_default, [b"4\tdefault\n"], mode="simple")
        assert_copy_in_match(
            nat_def, ref_def, text_g2, "COPY 1", "1", PQTRANS_IDLE, f"{proto_label}/in_text_def"
        )
        expected_after_text = [
            ["1", None, "10"],
            ["2", "", "20"],
            ["3", "é", "30"],
            ["4", "default", "7"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_after_text, f"{proto_label}/in_text"
        )
        h.assert_out_table_s0(b_nat, b_ref, f"{proto_label}/in_text")
        h.mysql_checkpoint(f"after_copy_in_text_{proto_label}")
        h.record_scenario(
            f"{proto_label}/copy_in_text_simple_and_chunked",
            {
                "protocol": proto_label,
                "g_header": nat_res["g_header"],
                "command": nat_res["final"]["command"],
                "default_command": nat_def["final"]["command"],
                "sent_bytes": len(text_stream),
                "rows_verified": len(expected_after_text),
            },
        )
        h.reset_in_table_s0(a_nat, a_ref)

        # ------------------------------------------------------------------
        # 2. COPY IN CSV: HEADER true, quoted comma/quote/multiline, UTF-8
        #    chunk splits, plus HEADER match pass & mismatch (22P04).
        # ------------------------------------------------------------------
        csv_payload = (
            "id,v,n\n"
            "1,,10\n"
            '2,"",20\n'
            "3,é,30\n"
            '5,"a,b""c\nd",50\n'
        ).encode("utf-8")
        csv_chunks = split_chunks(csv_payload, [5, 0, 1, 7, 2])
        sql_in_csv = (
            f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv, HEADER true)"
        )
        nat_csv = h.pq.run_copy_in(a_nat, sql_in_csv, csv_chunks, mode="simple")
        ref_csv = h.pq.run_copy_in(a_ref, sql_in_csv, csv_chunks, mode="simple")
        assert_copy_in_match(
            nat_csv, ref_csv, text_g3, "COPY 4", "4", PQTRANS_IDLE, f"{proto_label}/in_csv"
        )
        sql_in_csv_match = (
            f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv, HEADER match)"
        )
        nat_cm_ok = h.pq.run_copy_in(
            a_nat, sql_in_csv_match, [b"id,v,n\n6,matched,60\n"], mode="simple"
        )
        ref_cm_ok = h.pq.run_copy_in(
            a_ref, sql_in_csv_match, [b"id,v,n\n6,matched,60\n"], mode="simple"
        )
        assert_copy_in_match(
            nat_cm_ok,
            ref_cm_ok,
            text_g3,
            "COPY 1",
            "1",
            PQTRANS_IDLE,
            f"{proto_label}/in_csv_header_match_ok",
        )
        nat_cm_bad = h.pq.run_copy_in(
            a_nat, sql_in_csv_match, [b"wrong,v,n\n7,nope,70\n"], mode="simple"
        )
        ref_cm_bad = h.pq.run_copy_in(
            a_ref, sql_in_csv_match, [b"wrong,v,n\n7,nope,70\n"], mode="simple"
        )
        assert_copy_error_match(
            nat_cm_bad,
            ref_cm_bad,
            "22P04",
            PQTRANS_IDLE,
            f"{proto_label}/in_csv_header_match_bad",
        )
        expected_after_csv = [
            ["1", None, "10"],
            ["2", "", "20"],
            ["3", "é", "30"],
            ["5", 'a,b"c\nd', "50"],
            ["6", "matched", "60"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_after_csv, f"{proto_label}/in_csv"
        )
        h.assert_out_table_s0(b_nat, b_ref, f"{proto_label}/in_csv")
        h.mysql_checkpoint(f"after_copy_in_csv_{proto_label}")
        h.record_scenario(
            f"{proto_label}/copy_in_csv_simple_and_header",
            {
                "protocol": proto_label,
                "g_header": nat_csv["g_header"],
                "command": nat_csv["final"]["command"],
                "header_match_error": nat_cm_bad["final"]["errors"]["C"],
                "rows_verified": len(expected_after_csv),
            },
        )
        h.reset_in_table_s0(a_nat, a_ref)

        # ------------------------------------------------------------------
        # 3. COPY IN binary: Simple Query, split mid-header/mid-int4/mid-UTF8/
        #    mid-trailer, plus binary column-subset DEFAULT n=7.
        # ------------------------------------------------------------------
        bin_payload = build_pgcopy_binary(
            [
                [("int4", 1), ("text", None), ("int4", 10)],
                [("int4", 2), ("text", ""), ("int4", 20)],
                [("int4", 3), ("text", "é"), ("int4", 30)],
            ]
        )
        bin_chunks = split_chunks(bin_payload, [7, 0, 5, 3, 1, 9])
        sql_in_bin = f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT binary)"
        nat_bin = h.pq.run_copy_in(a_nat, sql_in_bin, bin_chunks, mode="simple")
        ref_bin = h.pq.run_copy_in(a_ref, sql_in_bin, bin_chunks, mode="simple")
        assert_copy_in_match(
            nat_bin, ref_bin, bin_g3, "COPY 3", "3", PQTRANS_IDLE, f"{proto_label}/in_binary"
        )
        bin_def_payload = build_pgcopy_binary([[("int4", 4), ("text", "default")]])
        sql_in_bin_def = f"COPY public.{h.in_table} (id, v) FROM STDIN WITH (FORMAT binary)"
        nat_bdef = h.pq.run_copy_in(
            a_nat, sql_in_bin_def, split_chunks(bin_def_payload, [10, 3, 1]), mode="simple"
        )
        ref_bdef = h.pq.run_copy_in(
            a_ref, sql_in_bin_def, split_chunks(bin_def_payload, [10, 3, 1]), mode="simple"
        )
        assert_copy_in_match(
            nat_bdef,
            ref_bdef,
            bin_g2,
            "COPY 1",
            "1",
            PQTRANS_IDLE,
            f"{proto_label}/in_binary_default",
        )
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_after_text, f"{proto_label}/in_binary"
        )
        h.assert_out_table_s0(b_nat, b_ref, f"{proto_label}/in_binary")
        h.mysql_checkpoint(f"after_copy_in_binary_{proto_label}")
        h.record_scenario(
            f"{proto_label}/copy_in_binary_simple_and_chunked",
            {
                "protocol": proto_label,
                "g_header": nat_bin["g_header"],
                "command": nat_bin["final"]["command"],
                "sent_bytes": len(bin_payload),
                "rows_verified": len(expected_after_text),
            },
        )
        h.reset_in_table_s0(a_nat, a_ref)

        # ------------------------------------------------------------------
        # 4. Zero-row COPY IN across text, CSV, CSV HEADER, binary.
        # ------------------------------------------------------------------
        zero_cases = [
            ("text", sql_in_text, [], text_g3),
            ("csv", f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv)", [], text_g3),
            ("csv_header", sql_in_csv, [b"id,v,n\n"], text_g3),
            ("binary", sql_in_bin, [PGCOPY_HEADER + PGCOPY_TRAILER], bin_g3),
        ]
        for zlabel, zsql, zchunks, zg in zero_cases:
            z_nat = h.pq.run_copy_in(a_nat, zsql, zchunks, mode="simple")
            z_ref = h.pq.run_copy_in(a_ref, zsql, zchunks, mode="simple")
            assert_copy_in_match(
                z_nat, z_ref, zg, "COPY 0", "0", PQTRANS_IDLE, f"{proto_label}/in_zero_{zlabel}"
            )
        h.assert_in_table_equal(a_nat, b_nat, a_ref, b_ref, S0_IN_ROWS, f"{proto_label}/in_zero")
        h.record_scenario(
            f"{proto_label}/copy_in_zero_rows_all_formats",
            {"protocol": proto_label, "formats": [c[0] for c in zero_cases]},
        )

        # ------------------------------------------------------------------
        # 5. Extended Query COPY IN: PQexecParams & PQprepare+PQdescribePrepared
        #    +PQexecPrepared across text, CSV, binary (including result_format=1
        #    on text COPY to verify Bind does not override G).
        # ------------------------------------------------------------------
        ext_in_cases = [
            ("params_text", "params", sql_in_text, [b"11\tparams_t\t11\n"], text_g3, 0),
            ("params_csv", "params", f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv)", [b'12,"params,c",12\n'], text_g3, 0),
            (
                "params_binary",
                "params",
                sql_in_bin,
                [build_pgcopy_binary([[("int4", 13), ("text", "params_b"), ("int4", 13)]])],
                bin_g3,
                1,
            ),
            ("prepared_text_binfmt", "prepared", sql_in_text, [b"14\tprep_t\t14\n"], text_g3, 1),
            ("prepared_csv", "prepared", sql_in_csv, [b"id,v,n\n15,prep_c,15\n"], text_g3, 0),
            (
                "prepared_binary",
                "prepared",
                sql_in_bin,
                [build_pgcopy_binary([[("int4", 16), ("text", "prep_b"), ("int4", 16)]])],
                bin_g3,
                1,
            ),
        ]
        for elabel, emode, esql, echunks, eg, erfmt in ext_in_cases:
            sname = h.next_stmt_name(elabel) if emode == "prepared" else None
            e_nat = h.pq.run_copy_in(
                a_nat, esql, echunks, mode=emode, stmt_name=sname, result_format=erfmt
            )
            e_ref = h.pq.run_copy_in(
                a_ref, esql, echunks, mode=emode, stmt_name=sname, result_format=erfmt
            )
            assert_copy_in_match(
                e_nat, e_ref, eg, "COPY 1", "1", PQTRANS_IDLE, f"{proto_label}/ext_in_{elabel}"
            )
        expected_ext_in = [
            ["11", "params_t", "11"],
            ["12", "params,c", "12"],
            ["13", "params_b", "13"],
            ["14", "prep_t", "14"],
            ["15", "prep_c", "15"],
            ["16", "prep_b", "16"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_ext_in, f"{proto_label}/ext_in"
        )
        h.record_scenario(
            f"{proto_label}/copy_in_extended_params_and_prepared",
            {"protocol": proto_label, "cases": [c[0] for c in ext_in_cases]},
        )
        h.reset_in_table_s0(a_nat, a_ref)

        # ------------------------------------------------------------------
        # 6. Explicit transaction COMMIT & ROLLBACK with observer B isolation.
        # ------------------------------------------------------------------
        for conn in (a_nat, a_ref):
            h.exec_ok(conn, "BEGIN", PGRES_COMMAND_OK)
            assert h.pq.transaction_status(conn) == PQTRANS_INTRANS
        tx_rb_nat = h.pq.run_copy_in(
            a_nat, sql_in_text, [b"21\ttx_rb\t21\n22\ttx_rb2\t22\n"], mode="simple"
        )
        tx_rb_ref = h.pq.run_copy_in(
            a_ref, sql_in_text, [b"21\ttx_rb\t21\n22\ttx_rb2\t22\n"], mode="simple"
        )
        assert_copy_in_match(
            tx_rb_nat,
            tx_rb_ref,
            text_g3,
            "COPY 2",
            "2",
            PQTRANS_INTRANS,
            f"{proto_label}/tx_rollback_copy",
        )
        expected_tx_mid = [
            ["21", "tx_rb", "21"],
            ["22", "tx_rb2", "22"],
            ["90", "base", "7"],
        ]
        assert h.query_in_table(a_nat)["rows_text"] == expected_tx_mid
        assert h.query_in_table(a_ref)["rows_text"] == expected_tx_mid
        # Observer B must still see S0 before COMMIT.
        assert h.query_in_table(b_nat)["rows_text"] == S0_IN_ROWS
        assert h.query_in_table(b_ref)["rows_text"] == S0_IN_ROWS
        for conn in (a_nat, a_ref):
            h.exec_ok(conn, "ROLLBACK", PGRES_COMMAND_OK)
            assert h.pq.transaction_status(conn) == PQTRANS_IDLE
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, S0_IN_ROWS, f"{proto_label}/after_tx_rollback"
        )

        # Now BEGIN -> binary COPY IN -> verify B still S0 -> COMMIT -> B & MySQL see rows.
        for conn in (a_nat, a_ref):
            h.exec_ok(conn, "BEGIN", PGRES_COMMAND_OK)
        tx_cm_payload = build_pgcopy_binary(
            [
                [("int4", 31), ("text", "tx_commit_1"), ("int4", 31)],
                [("int4", 32), ("text", None), ("int4", 32)],
            ]
        )
        tx_cm_nat = h.pq.run_copy_in(a_nat, sql_in_bin, [tx_cm_payload], mode="params")
        tx_cm_ref = h.pq.run_copy_in(a_ref, sql_in_bin, [tx_cm_payload], mode="params")
        assert_copy_in_match(
            tx_cm_nat,
            tx_cm_ref,
            bin_g3,
            "COPY 2",
            "2",
            PQTRANS_INTRANS,
            f"{proto_label}/tx_commit_copy",
        )
        assert h.query_in_table(b_nat)["rows_text"] == S0_IN_ROWS
        assert h.query_in_table(b_ref)["rows_text"] == S0_IN_ROWS
        for conn in (a_nat, a_ref):
            h.exec_ok(conn, "COMMIT", PGRES_COMMAND_OK)
            assert h.pq.transaction_status(conn) == PQTRANS_IDLE
        expected_tx_commit = [
            ["31", "tx_commit_1", "31"],
            ["32", None, "32"],
            ["90", "base", "7"],
        ]
        h.assert_in_table_equal(
            a_nat, b_nat, a_ref, b_ref, expected_tx_commit, f"{proto_label}/after_tx_commit"
        )
        h.mysql_checkpoint(f"after_copy_in_tx_commit_{proto_label}")
        h.record_scenario(
            f"{proto_label}/copy_in_transaction_commit_and_rollback",
            {
                "protocol": proto_label,
                "rollback_verified": True,
                "commit_verified": True,
                "observer_isolation_verified": True,
            },
        )
        h.reset_in_table_s0(a_nat, a_ref)

        # ------------------------------------------------------------------
        # 7. COPY OUT: all 3 formats (text, custom text, CSV, CSV+HEADER+
        #    FORCE_QUOTE, binary), Simple & Extended (PQexecParams &
        #    PQprepare+PQexecPrepared with result_format=1), full table,
        #    reordered column list (v, id), filtered query, zero rows, and
        #    transactional snapshot isolation.
        # ------------------------------------------------------------------
        ordered_q = f"SELECT id, v FROM public.{h.out_table} ORDER BY id"
        ordered_out_cases = [
            ("text_simple", "simple", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT text)", text_h2, 0),
            ("text_params", "params", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT text)", text_h2, 0),
            ("text_prepared_binfmt", "prepared", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT text)", text_h2, 1),
            (
                "text_custom_opts",
                "simple",
                f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT text, DELIMITER '|', NULL '<nil>', ENCODING 'UTF8')",
                text_h2,
                0,
            ),
            ("csv_simple", "simple", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT csv)", text_h2, 0),
            (
                "csv_header_force_quote",
                "params",
                f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT csv, HEADER true, FORCE_QUOTE (v))",
                text_h2,
                0,
            ),
            ("binary_simple", "simple", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT binary)", bin_h2, 0),
            ("binary_params", "params", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT binary)", bin_h2, 1),
            ("binary_prepared", "prepared", f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT binary)", bin_h2, 1),
        ]
        out_byte_sizes: dict[str, int] = {}
        for olabel, omode, osql, oh, orfmt in ordered_out_cases:
            sname = h.next_stmt_name(olabel) if omode == "prepared" else None
            o_nat = h.pq.run_copy_out(a_nat, osql, mode=omode, stmt_name=sname, result_format=orfmt)
            o_ref = h.pq.run_copy_out(a_ref, osql, mode=omode, stmt_name=sname, result_format=orfmt)
            assert_copy_out_match(
                o_nat,
                o_ref,
                oh,
                "COPY 5",
                "5",
                PQTRANS_IDLE,
                f"{proto_label}/out_{olabel}",
                exact_bytes=True,
            )
            out_byte_sizes[olabel] = len(o_nat["payload"])
            # Independently decode payloads to verify real values, not just raw tags.
            if olabel == "text_simple":
                assert parse_pgcopy_text_rows(o_nat["payload"]) == S0_OUT_ROWS
            elif olabel == "csv_simple":
                hdr, decoded_csv = parse_pgcopy_csv_rows(o_nat["payload"], has_header=False)
                assert hdr is None and decoded_csv == S0_OUT_ROWS
            elif olabel == "csv_header_force_quote":
                hdr, decoded_csv = parse_pgcopy_csv_rows(o_nat["payload"], has_header=True)
                assert hdr == ["id", "v"] and decoded_csv == S0_OUT_ROWS
            elif olabel == "binary_simple":
                assert parse_pgcopy_binary(o_nat["payload"], ["int4", "text"]) == S0_OUT_ROWS

        # Full table & reordered column list (v, id) in all 3 formats (multiset comparison).
        s0_out_reordered = sorted([[r[1], r[0]] for r in S0_OUT_ROWS], key=lambda x: int(x[1] or "0"))
        for fmt, hdr_exp, col_kinds in (
            ("text", text_h2, ["text", "int4"]),
            ("csv", text_h2, ["text", "int4"]),
            ("binary", bin_h2, ["text", "int4"]),
        ):
            tbl_sql = f"COPY public.{h.out_table} TO STDOUT WITH (FORMAT {fmt})"
            tn = h.pq.run_copy_out(a_nat, tbl_sql, mode="simple")
            tr = h.pq.run_copy_out(a_ref, tbl_sql, mode="simple")
            assert_copy_out_match(
                tn, tr, hdr_exp, "COPY 5", "5", PQTRANS_IDLE, f"{proto_label}/out_tbl_{fmt}", exact_bytes=False
            )
            if fmt == "text":
                nat_rows = sorted(parse_pgcopy_text_rows(tn["payload"]), key=lambda x: int(x[0] or "0"))
                ref_rows = sorted(parse_pgcopy_text_rows(tr["payload"]), key=lambda x: int(x[0] or "0"))
            elif fmt == "csv":
                nat_rows = sorted(parse_pgcopy_csv_rows(tn["payload"])[1], key=lambda x: int(x[0] or "0"))
                ref_rows = sorted(parse_pgcopy_csv_rows(tr["payload"])[1], key=lambda x: int(x[0] or "0"))
            else:
                nat_rows = sorted(parse_pgcopy_binary(tn["payload"], ["int4", "text"]), key=lambda x: int(x[0] or "0"))
                ref_rows = sorted(parse_pgcopy_binary(tr["payload"], ["int4", "text"]), key=lambda x: int(x[0] or "0"))
            assert nat_rows == S0_OUT_ROWS and ref_rows == S0_OUT_ROWS

            col_sql = f"COPY public.{h.out_table} (v, id) TO STDOUT WITH (FORMAT {fmt})"
            cn = h.pq.run_copy_out(a_nat, col_sql, mode="params")
            cr = h.pq.run_copy_out(a_ref, col_sql, mode="params")
            assert_copy_out_match(
                cn, cr, hdr_exp, "COPY 5", "5", PQTRANS_IDLE, f"{proto_label}/out_cols_{fmt}", exact_bytes=False
            )
            if fmt == "text":
                n_reord = sorted(parse_pgcopy_text_rows(cn["payload"]), key=lambda x: int(x[1] or "0"))
                r_reord = sorted(parse_pgcopy_text_rows(cr["payload"]), key=lambda x: int(x[1] or "0"))
            elif fmt == "csv":
                n_reord = sorted(parse_pgcopy_csv_rows(cn["payload"])[1], key=lambda x: int(x[1] or "0"))
                r_reord = sorted(parse_pgcopy_csv_rows(cr["payload"])[1], key=lambda x: int(x[1] or "0"))
            else:
                n_reord = sorted(parse_pgcopy_binary(cn["payload"], col_kinds), key=lambda x: int(x[1] or "0"))
                r_reord = sorted(parse_pgcopy_binary(cr["payload"], col_kinds), key=lambda x: int(x[1] or "0"))
            assert n_reord == s0_out_reordered and r_reord == s0_out_reordered

        # Filtered query (COPY 4) & Zero-row COPY OUT (COPY 0) across formats.
        filt_sql = f"COPY (SELECT id, v FROM public.{h.out_table} WHERE id >= 2 ORDER BY id) TO STDOUT WITH (FORMAT binary)"
        fn_res = h.pq.run_copy_out(a_nat, filt_sql, mode="simple")
        fr_res = h.pq.run_copy_out(a_ref, filt_sql, mode="simple")
        assert_copy_out_match(
            fn_res, fr_res, bin_h2, "COPY 4", "4", PQTRANS_IDLE, f"{proto_label}/out_filtered"
        )
        assert parse_pgcopy_binary(fn_res["payload"], ["int4", "text"]) == S0_OUT_ROWS[1:]

        zero_q = f"SELECT id, v FROM public.{h.out_table} WHERE id < 0"
        zero_out_cases = [
            ("text", f"COPY ({zero_q}) TO STDOUT WITH (FORMAT text)", text_h2, b""),
            ("csv", f"COPY ({zero_q}) TO STDOUT WITH (FORMAT csv)", text_h2, b""),
            ("csv_header", f"COPY ({zero_q}) TO STDOUT WITH (FORMAT csv, HEADER true)", text_h2, b"id,v\n"),
            ("binary", f"COPY ({zero_q}) TO STDOUT WITH (FORMAT binary)", bin_h2, PGCOPY_HEADER + PGCOPY_TRAILER),
        ]
        for zlabel, zsql, zh, expected_payload in zero_out_cases:
            zn = h.pq.run_copy_out(a_nat, zsql, mode="simple")
            zr = h.pq.run_copy_out(a_ref, zsql, mode="simple")
            assert_copy_out_match(
                zn, zr, zh, "COPY 0", "0", PQTRANS_IDLE, f"{proto_label}/out_zero_{zlabel}"
            )
            assert zn["payload"] == expected_payload, (zlabel, zn["payload"], expected_payload)

        # Transactional snapshot visibility on COPY OUT (A mutates, A sees new value, B sees S0, ROLLBACK restores S0).
        for conn in (a_nat, a_ref):
            h.exec_ok(conn, "BEGIN", PGRES_COMMAND_OK)
            h.exec_ok(
                conn,
                f"UPDATE public.{h.out_table} SET v = 'tx_visible_only_to_a' WHERE id = 2",
                PGRES_COMMAND_OK,
            )
        tx_out_sql = f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT text)"
        tx_a_nat = h.pq.run_copy_out(a_nat, tx_out_sql, mode="simple")
        tx_a_ref = h.pq.run_copy_out(a_ref, tx_out_sql, mode="simple")
        assert_copy_out_match(
            tx_a_nat, tx_a_ref, text_h2, "COPY 5", "5", PQTRANS_INTRANS, f"{proto_label}/out_tx_a"
        )
        assert b"tx_visible_only_to_a" in tx_a_nat["payload"]
        tx_b_nat = h.pq.run_copy_out(b_nat, tx_out_sql, mode="simple")
        tx_b_ref = h.pq.run_copy_out(b_ref, tx_out_sql, mode="simple")
        assert_copy_out_match(
            tx_b_nat, tx_b_ref, text_h2, "COPY 5", "5", PQTRANS_IDLE, f"{proto_label}/out_tx_b"
        )
        assert b"tx_visible_only_to_a" not in tx_b_nat["payload"]
        for conn in (a_nat, a_ref):
            h.exec_ok(conn, "ROLLBACK", PGRES_COMMAND_OK)
        h.assert_out_table_s0(b_nat, b_ref, f"{proto_label}/after_out_tx_rollback")
        h.mysql_checkpoint(f"after_copy_out_{proto_label}")
        h.record_scenario(
            f"{proto_label}/copy_out_all_formats_table_columns_query_and_zero",
            {
                "protocol": proto_label,
                "ordered_byte_sizes": out_byte_sizes,
                "filtered_bytes": len(fn_res["payload"]),
                "snapshot_isolation_verified": True,
            },
        )

        # ------------------------------------------------------------------
        # 8. Bidirectional COPY OUT -> COPY IN roundtrip across all 3 formats
        #    using real PQgetCopyData chunks fed into PQputCopyData.
        # ------------------------------------------------------------------
        for fmt, gh in (("text", text_h2), ("csv", text_h2), ("binary", bin_h2)):
            out_sql = f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT {fmt})"
            in_sql = f"COPY public.{h.mirror_table} (id, v) FROM STDIN WITH (FORMAT {fmt})"
            o_nat = h.pq.run_copy_out(a_nat, out_sql, mode="simple")
            o_ref = h.pq.run_copy_out(a_ref, out_sql, mode="simple")
            assert_copy_out_match(
                o_nat, o_ref, gh, "COPY 5", "5", PQTRANS_IDLE, f"{proto_label}/rt_out_{fmt}"
            )
            i_nat = h.pq.run_copy_in(a_nat, in_sql, o_nat["chunks"], mode="simple")
            i_ref = h.pq.run_copy_in(a_ref, in_sql, o_ref["chunks"], mode="simple")
            assert_copy_in_match(
                i_nat, i_ref, gh, "COPY 5", "5", PQTRANS_IDLE, f"{proto_label}/rt_in_{fmt}"
            )
            assert h.query_mirror_table(a_nat)["rows_text"] == S0_OUT_ROWS
            assert h.query_mirror_table(b_nat)["rows_text"] == S0_OUT_ROWS
            assert h.query_mirror_table(a_ref)["rows_text"] == S0_OUT_ROWS
            assert h.query_mirror_table(b_ref)["rows_text"] == S0_OUT_ROWS
            for conn in (a_nat, a_ref):
                h.exec_ok(conn, f"DELETE FROM public.{h.mirror_table}", PGRES_COMMAND_OK)
        h.record_scenario(
            f"{proto_label}/copy_roundtrip_out_to_in_all_formats",
            {"protocol": proto_label, "formats": ["text", "csv", "binary"]},
        )

        # ------------------------------------------------------------------
        # 9. Multi-statement Simple Query via PQsendQuery + PQgetResult.
        # ------------------------------------------------------------------
        ms_out_sql = (
            f"COPY (SELECT id, v FROM public.{h.out_table} WHERE id = 1) TO STDOUT; "
            "SELECT 42::int4 AS after_copy"
        )
        ms_out_nat = h.pq.run_multi_stmt_copy(a_nat, ms_out_sql)
        ms_out_ref = h.pq.run_multi_stmt_copy(a_ref, ms_out_sql)
        assert ms_out_nat["copy_out_payloads"] == [b"1\t\\N\n"]
        assert ms_out_ref["copy_out_payloads"] == [b"1\t\\N\n"]
        assert ms_out_nat["steps"][1]["result"]["command"] == "COPY 1"
        assert ms_out_ref["steps"][1]["result"]["command"] == "COPY 1"
        assert ms_out_nat["steps"][2]["result"]["rows_text"] == [["42"]]
        assert ms_out_ref["steps"][2]["result"]["rows_text"] == [["42"]]
        assert ms_out_nat["tx_status"] == PQTRANS_IDLE and ms_out_ref["tx_status"] == PQTRANS_IDLE

        ms_in_ok_sql = (
            f"COPY public.{h.in_table} (id, v, n) FROM STDIN; "
            f"SELECT count(*) FROM public.{h.in_table}"
        )
        ms_in_nat = h.pq.run_multi_stmt_copy(a_nat, ms_in_ok_sql, copy_in_chunks=[b"40\tms_ok\t40\n"])
        ms_in_ref = h.pq.run_multi_stmt_copy(a_ref, ms_in_ok_sql, copy_in_chunks=[b"40\tms_ok\t40\n"])
        assert ms_in_nat["steps"][1]["result"]["command"] == "COPY 1"
        assert ms_in_ref["steps"][1]["result"]["command"] == "COPY 1"
        assert ms_in_nat["steps"][2]["result"]["rows_text"] == [["2"]]
        assert ms_in_ref["steps"][2]["result"]["rows_text"] == [["2"]]
        h.reset_in_table_s0(a_nat, a_ref)

        ms_in_fail_sql = (
            f"COPY public.{h.in_table} (id, v, n) FROM STDIN; "
            f"INSERT INTO public.{h.in_table} VALUES (999, 'must_skip', 99)"
        )
        ms_fail_nat = h.pq.run_multi_stmt_copy(
            a_nat, ms_in_fail_sql, copy_in_chunks=[b"bad_int\tx\t1\n"]
        )
        ms_fail_ref = h.pq.run_multi_stmt_copy(
            a_ref, ms_in_fail_sql, copy_in_chunks=[b"bad_int\tx\t1\n"]
        )
        assert len(ms_fail_nat["steps"]) == 2 and len(ms_fail_ref["steps"]) == 2
        assert ms_fail_nat["steps"][1]["result"]["status"] == PGRES_FATAL_ERROR
        assert ms_fail_ref["steps"][1]["result"]["status"] == PGRES_FATAL_ERROR
        assert ms_fail_nat["steps"][1]["result"]["errors"]["C"] == "22P02"
        assert ms_fail_ref["steps"][1]["result"]["errors"]["C"] == "22P02"
        h.assert_in_table_equal(a_nat, b_nat, a_ref, b_ref, S0_IN_ROWS, f"{proto_label}/ms_fail")
        h.record_scenario(
            f"{proto_label}/copy_multi_statement_simple",
            {"protocol": proto_label, "copy_out_then_select": True, "copy_in_fail_skips_trailing": True},
        )

        # ------------------------------------------------------------------
        # 10. COPY IN error cases & recovery (CopyFail, bad int, PK dup,
        #     NOT NULL, CHECK, format errors, binary errors) — each preceded
        #     by a valid row to prove zero partial commit & clean recovery.
        # ------------------------------------------------------------------
        valid_bin_row = (
            struct.pack("!h", 3)
            + struct.pack("!ii", 4, 50)
            + struct.pack("!i", 6)
            + b"prefix"
            + struct.pack("!ii", 4, 50)
        )
        bad_bin_colcount = (
            PGCOPY_HEADER
            + valid_bin_row
            + struct.pack("!h", 2)
            + struct.pack("!ii", 4, 51)
            + struct.pack("!i", 1)
            + b"x"
            + PGCOPY_TRAILER
        )
        bad_bin_intlen = (
            PGCOPY_HEADER
            + valid_bin_row
            + struct.pack("!h", 3)
            + struct.pack("!i", 2)
            + b"\x00\x01"
            + struct.pack("!i", 1)
            + b"x"
            + struct.pack("!ii", 4, 51)
            + PGCOPY_TRAILER
        )

        error_cases: list[tuple[str, str, str, list[bytes], str | None, str, bool]] = [
            ("copyfail_simple_auto", "simple", sql_in_text, [b"50\tprefix\t50\n"], "fixture client abort", "57014", False),
            ("copyfail_params_auto", "params", sql_in_text, [b"50\tprefix\t50\n"], "fixture extended abort", "57014", False),
            ("copyfail_simple_tx", "simple", sql_in_text, [b"50\tprefix\t50\n"], "fixture tx abort", "57014", True),
            ("bad_int_text_simple", "simple", sql_in_text, [b"50\tprefix\t50\n", b"not_int\tbad\t10\n"], None, "22P02", False),
            ("bad_int_text_params", "params", sql_in_text, [b"50\tprefix\t50\n", b"not_int\tbad\t10\n"], None, "22P02", False),
            ("bad_int_text_tx", "simple", sql_in_text, [b"50\tprefix\t50\n", b"not_int\tbad\t10\n"], None, "22P02", True),
            ("bad_int_csv", "simple", f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv)", [b"50,prefix,50\nbad_int,x,10\n"], None, "22P02", False),
            ("dup_pk", "simple", sql_in_text, [b"50\tprefix\t50\n90\tdup\t10\n"], None, "23505", False),
            ("not_null", "simple", sql_in_text, [b"50\tprefix\t50\n51\tbad_null\t\\N\n"], None, "23502", False),
            ("check_violation", "simple", sql_in_text, [b"50\tprefix\t50\n51\tbad_chk\t-1\n"], None, "23514", False),
            ("text_too_few_cols", "simple", sql_in_text, [b"50\tprefix\t50\n51\tonly_two\n"], None, "22P04", False),
            ("text_too_many_cols", "simple", sql_in_text, [b"50\tprefix\t50\n51\ta\t10\tbonus\n"], None, "22P04", False),
            ("csv_unclosed_quote", "simple", f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT csv)", [b'50,prefix,50\n51,"unclosed,10\n'], None, "22P04", False),
            ("bin_bad_signature", "simple", sql_in_bin, [b"BADSIGNATUR1234567890"], None, "22P04", False),
            ("bin_truncated_header", "simple", sql_in_bin, [b"PGCOPY\n\xff"], None, "22P04", False),
            ("bin_wrong_colcount", "simple", sql_in_bin, [bad_bin_colcount], None, "22P04", False),
            ("bin_bad_int4_len", "simple", sql_in_bin, [bad_bin_intlen], None, "22P03", False),
        ]
        recorded_errors: dict[str, str] = {}
        for err_label, emode, esql, echunks, efail, exp_state, in_tx in error_cases:
            if in_tx:
                for conn in (a_nat, a_ref):
                    h.exec_ok(conn, "BEGIN", PGRES_COMMAND_OK)
            en = h.pq.run_copy_in(a_nat, esql, echunks, errormsg=efail, mode=emode)
            er = h.pq.run_copy_in(a_ref, esql, echunks, errormsg=efail, mode=emode)
            exp_tx = PQTRANS_INERROR if in_tx else PQTRANS_IDLE
            assert_copy_error_match(
                en, er, exp_state, exp_tx, f"{proto_label}/err_{err_label}"
            )
            recorded_errors[err_label] = en["final"]["errors"]["C"]
            if in_tx:
                # Verify 25P02 in aborted tx, then ROLLBACK to IDLE.
                for side, conn in (("native", a_nat), ("reference", a_ref)):
                    aborted = h.pq.exec_simple(conn, "SELECT 1")
                    assert aborted["status"] == PGRES_FATAL_ERROR, (err_label, side, aborted)
                    assert aborted["errors"]["C"] == "25P02", (err_label, side, aborted)
                    h.exec_ok(conn, "ROLLBACK", PGRES_COMMAND_OK)
                    assert h.pq.transaction_status(conn) == PQTRANS_IDLE
            # Zero partial commit: S0 must be completely intact on A and B.
            h.assert_in_table_equal(
                a_nat, b_nat, a_ref, b_ref, S0_IN_ROWS, f"{proto_label}/err_{err_label}_s0"
            )
            # Same connection must recover cleanly for subsequent SELECT.
            assert h.exec_ok(a_nat, "SELECT 1::int4", PGRES_TUPLES_OK)["rows_text"] == [["1"]]
            assert h.exec_ok(a_ref, "SELECT 1::int4", PGRES_TUPLES_OK)["rows_text"] == [["1"]]

        # Verify a fresh valid COPY IN succeeds on the recovered connection A.
        rec_nat = h.pq.run_copy_in(a_nat, sql_in_text, [b"60\trecovered\t60\n"], mode="simple")
        rec_ref = h.pq.run_copy_in(a_ref, sql_in_text, [b"60\trecovered\t60\n"], mode="simple")
        assert_copy_in_match(
            rec_nat, rec_ref, text_g3, "COPY 1", "1", PQTRANS_IDLE, f"{proto_label}/recovered_copy"
        )
        h.reset_in_table_s0(a_nat, a_ref)
        h.assert_out_table_s0(b_nat, b_ref, f"{proto_label}/after_errors")
        h.mysql_checkpoint(f"after_copy_errors_{proto_label}")
        h.record_scenario(
            f"{proto_label}/copy_in_errors_and_recovery",
            {
                "protocol": proto_label,
                "error_sqlstates": recorded_errors,
                "recovered_copy_ok": True,
            },
        )

        # ------------------------------------------------------------------
        # 11. Pre-execution errors (differential) & AsterSQL rejection bounds.
        # ------------------------------------------------------------------
        pre_err_cases = [
            ("unknown_table_in", "in", "simple", "COPY public.no_such_copy_tbl_28 FROM STDIN", "42P01"),
            ("unknown_table_out", "out", "params", "COPY public.no_such_copy_tbl_28 TO STDOUT", "42P01"),
            ("unknown_col_in", "in", "simple", f"COPY public.{h.in_table} (no_such_col) FROM STDIN", "42703"),
            ("unknown_col_out", "out", "params", f"COPY public.{h.out_table} (no_such_col) TO STDOUT", "42703"),
            ("div_zero_out", "out", "simple", "COPY (SELECT 1::int4 / 0::int4) TO STDOUT", "22012"),
        ]
        pre_phases: dict[str, dict[str, str]] = {}
        for plabel, direction, pmode, psql, exp_state in pre_err_cases:
            if direction == "in":
                pn = h.pq.run_copy_in(a_nat, psql, [], mode=pmode)
                pr = h.pq.run_copy_in(a_ref, psql, [], mode=pmode)
            else:
                pn = h.pq.run_copy_out(a_nat, psql, mode=pmode)
                pr = h.pq.run_copy_out(a_ref, psql, mode=pmode)
            assert_copy_error_match(pn, pr, exp_state, PQTRANS_IDLE, f"{proto_label}/pre_{plabel}")
            pre_phases[plabel] = {
                "native_phase": pn["phase"],
                "reference_phase": pr["phase"],
                "sqlstate": pn["final"]["errors"]["C"],
            }

        # AsterSQL-only capability rejection boundaries (never executed against reference).
        forbidden_file = f"/tmp/astersql_pg_copy_28_forbidden_{os.getpid()}.txt"
        assert not os.path.exists(forbidden_file)
        aster_boundaries = [
            ("file_out", "out", f"COPY public.{h.out_table} TO '{forbidden_file}'"),
            ("program_out", "out", f"COPY public.{h.out_table} TO PROGRAM 'true'"),
            ("file_in", "in", f"COPY public.{h.in_table} FROM '{forbidden_file}'"),
            ("where_in", "in", f"COPY public.{h.in_table} FROM STDIN WHERE id > 0"),
            ("start_replication", "out", "START_REPLICATION SLOT s LOGICAL 0/0"),
        ]
        boundary_states: dict[str, str] = {}
        for blabel, bdir, bsql in aster_boundaries:
            res = (
                h.pq.run_copy_in(a_nat, bsql, [], mode="simple")
                if bdir == "in"
                else h.pq.run_copy_out(a_nat, bsql, mode="simple")
            )
            assert res["phase"] in ("pre_G", "pre_H"), (blabel, res)
            assert res["final"]["status"] == PGRES_FATAL_ERROR, (blabel, res)
            assert res["final"]["errors"]["C"] == "0A000", (blabel, res["final"]["errors"])
            assert res["tx_status"] == PQTRANS_IDLE, (blabel, res)
            boundary_states[blabel] = res["final"]["errors"]["C"]
        assert not os.path.exists(forbidden_file), "forbidden COPY TO file was created!"
        assert h.exec_ok(a_nat, "SELECT 2::int4", PGRES_TUPLES_OK)["rows_text"] == [["2"]]
        h.record_scenario(
            f"{proto_label}/copy_pre_exec_errors_and_boundaries",
            {
                "protocol": proto_label,
                "differential_pre_errors": pre_phases,
                "astersql_boundaries": boundary_states,
            },
        )

        # ------------------------------------------------------------------
        # 12. Fresh connection A2 verification after closing A.
        # ------------------------------------------------------------------
        h.close_conn(a_nat)
        h.close_conn(a_ref)
        a2_nat = h.open_conn("native", proto_label, expected_full_proto)
        a2_ref = h.open_conn("reference", proto_label, expected_full_proto)
        try:
            a2_out_nat = h.pq.run_copy_out(
                a2_nat, f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT binary)", mode="simple"
            )
            a2_out_ref = h.pq.run_copy_out(
                a2_ref, f"COPY ({ordered_q}) TO STDOUT WITH (FORMAT binary)", mode="simple"
            )
            assert_copy_out_match(
                a2_out_nat,
                a2_out_ref,
                bin_h2,
                "COPY 5",
                "5",
                PQTRANS_IDLE,
                f"{proto_label}/a2_copy_out",
            )
            a2_in_nat = h.pq.run_copy_in(
                a2_nat,
                f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT text)",
                [b"70\ta2_fresh\t70\n"],
                mode="simple",
            )
            a2_in_ref = h.pq.run_copy_in(
                a2_ref,
                f"COPY public.{h.in_table} (id, v, n) FROM STDIN WITH (FORMAT text)",
                [b"70\ta2_fresh\t70\n"],
                mode="simple",
            )
            assert_copy_in_match(
                a2_in_nat,
                a2_in_ref,
                text_g3,
                "COPY 1",
                "1",
                PQTRANS_IDLE,
                f"{proto_label}/a2_copy_in",
            )
            h.reset_in_table_s0(a2_nat, a2_ref)
            h.record_scenario(
                f"{proto_label}/copy_a2_fresh_connection",
                {"protocol": proto_label, "a2_out_bytes": len(a2_out_nat["payload"])},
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
    """Offline pure-Python verification of binary/text/CSV codecs and DSN redaction."""
    sample = [
        [("int4", 1), ("text", None), ("int4", 10)],
        [("int4", 2), ("text", ""), ("int4", 20)],
        [("int4", 3), ("text", "é"), ("int4", 30)],
    ]
    raw = build_pgcopy_binary(sample)
    assert raw[:19] == PGCOPY_HEADER
    assert raw[-2:] == PGCOPY_TRAILER
    decoded = parse_pgcopy_binary(raw, ["int4", "text", "int4"])
    assert decoded == [["1", None, "10"], ["2", "", "20"], ["3", "é", "30"]]
    assert parse_pgcopy_binary(PGCOPY_HEADER + PGCOPY_TRAILER, ["int4", "text"]) == []

    txt = b"1\t\\N\n2\t\n3\t\xc3\xa9\n4\ta\\tb,c\"d\\\\e\\rf\\ng\n5\t\\\\N\n"
    assert parse_pgcopy_text_rows(txt) == S0_OUT_ROWS

    csv_raw = b'id,v\n1,\n2,""\n3,\xc3\xa9\n4,"a\tb,c""d\\e\rf\ng"\n5,\\N\n'
    hdr, csv_rows = parse_pgcopy_csv_rows(csv_raw, has_header=True)
    assert hdr == ["id", "v"] and csv_rows == S0_OUT_ROWS

    secret = "postgres://user:super_secret_pw@127.0.0.1:5432/refdb"
    redacted = _sanitize_value(
        {"dsn": secret, "msg": f"failed connecting to {secret}", "nested": [secret]},
        (secret,),
    )
    assert secret not in json.dumps(redacted)
    assert redacted["dsn"] == "<redacted>"
    print("pg_copy_libpq.py --self-test ok", flush=True)


def main() -> None:
    if len(sys.argv) == 2 and sys.argv[1] == "--self-test":
        run_self_test()
        return

    assert len(sys.argv) == 7, (
        "usage: pg_copy_libpq.py <pg_port> <database> <evidence_dir> "
        "<in_table> <out_table> <mirror_table>"
    )
    pg_port = int(sys.argv[1])
    database = sys.argv[2]
    evidence_dir = Path(sys.argv[3])
    in_table = sys.argv[4]
    out_table = sys.argv[5]
    mirror_table = sys.argv[6]

    for ident in (database, in_table, out_table, mirror_table):
        assert ident.replace("_", "").isalnum(), f"invalid identifier: {ident!r}"

    harness = DualCopyHarness(
        pg_port=pg_port,
        database=database,
        evidence_dir=evidence_dir,
        in_table=in_table,
        out_table=out_table,
        mirror_table=mirror_table,
    )
    cleanup_errors: list[str] = []
    try:
        for proto_label, expected_full_proto in PROTOCOLS:
            run_protocol_suite(harness, proto_label, expected_full_proto)
    finally:
        cleanup_errors = harness.cleanup_all()
        harness.write_evidence(cleanup_errors)

    assert not cleanup_errors, f"cleanup errors occurred: {cleanup_errors}"
    v = harness._versions
    print(
        f"pg_copy_28 ok: libpq={v.get('libpq_version')} "
        f"native={v.get('native_server_version')} "
        f"reference={v.get('reference_server_version')} "
        f"(is_18_4={v.get('reference_is_18_4')}, is_18_6={v.get('reference_is_18_6')}, "
        f"exact_18_6_verified={v.get('exact_18_6_verified')}) "
        f"scenarios={len(harness._scenarios)} checkpoints={len(harness._checkpoints)}",
        flush=True,
    )


if __name__ == "__main__":
    main()
