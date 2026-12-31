# Copyright 2026 AsterSQL.
"""Shared PostgreSQL + MySQL dual-entry coexistence harness for pg20_coexist tests.

Reuses system libpq (`PG_LIBPQ_LIBRARY`) via `pg16_libpq_common.LibpqClient` / `RawPgWire`
and connects to the same AsterSQL server's MySQL listener over a real MySQL wire client
preserving full ColumnDefinition41 metadata, text/binary prepared rows, and diagnostics.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import socket
import struct
import sys
import time
from typing import Any

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

import pg16_libpq_common as pg16  # noqa: E402
from pg16_libpq_common import (  # noqa: E402
    CONNECTION_OK,
    PGRES_COMMAND_OK,
    PGRES_EMPTY_QUERY,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PQTRANS_ACTIVE,
    PQTRANS_IDLE,
    PQTRANS_INERROR,
    PQTRANS_INTRANS,
    PQTRANS_UNKNOWN,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    LibpqClient,
    RawPgWire,
    build_bind,
    build_close,
    build_describe,
    build_execute,
    build_parse,
    observe,
    parse_data_row,
    parse_error_fields,
    parse_param_desc,
    parse_row_desc,
)

# PostgreSQL OIDs
OID_BOOL = 16
OID_INT8 = 20
OID_INT2 = 21
OID_INT4 = 23
OID_TEXT = 25
OID_OID = 26
OID_VARCHAR = 1043
OID_TIMESTAMPTZ = 1184
OID_REGTYPE = 2206

# MySQL protocol field type codes & flags
MYSQL_TYPE_TINY = 0x01
MYSQL_TYPE_SHORT = 0x02
MYSQL_TYPE_LONG = 0x03
MYSQL_TYPE_FLOAT = 0x04
MYSQL_TYPE_DOUBLE = 0x05
MYSQL_TYPE_NULL = 0x06
MYSQL_TYPE_TIMESTAMP = 0x07
MYSQL_TYPE_LONGLONG = 0x08
MYSQL_TYPE_INT24 = 0x09
MYSQL_TYPE_DATE = 0x0A
MYSQL_TYPE_TIME = 0x0B
MYSQL_TYPE_DATETIME = 0x0C
MYSQL_TYPE_VARCHAR = 0x0F
MYSQL_TYPE_NEWDECIMAL = 0xF6
MYSQL_TYPE_TINY_BLOB = 0xF9
MYSQL_TYPE_MEDIUM_BLOB = 0xFA
MYSQL_TYPE_LONG_BLOB = 0xFB
MYSQL_TYPE_BLOB = 0xFC
MYSQL_TYPE_VAR_STRING = 0xFD
MYSQL_TYPE_STRING = 0xFE

MYSQL_NOT_NULL_FLAG = 0x0001
MYSQL_PRI_KEY_FLAG = 0x0002
MYSQL_UNSIGNED_FLAG = 0x0020
MYSQL_BINARY_FLAG = 0x0080

TX_STATUS_CHAR = {
    PQTRANS_IDLE: "I",
    PQTRANS_ACTIVE: "A",
    PQTRANS_INTRANS: "T",
    PQTRANS_INERROR: "E",
    PQTRANS_UNKNOWN: "?",
}

_REDACT_TOKENS = ("password", "secret", "cancel_key", "dsn", "token", "auth_data")


def redact_text(text: str) -> str:
    """Scrub sensitive env values (DSN, passwords, tokens) if they appear in text."""
    out = text
    for env_key in (
        "PG18_REFERENCE_DSN",
        "MYSQL8_REFERENCE_PASSWORD",
        "PGPASSWORD",
        "TIDB_REFERENCE_PASSWORD",
    ):
        secret = os.environ.get(env_key, "").strip()
        if secret and secret in out:
            out = out.replace(secret, f"<redacted:{env_key}>")
    return out


def redact(value: Any) -> Any:
    if isinstance(value, dict):
        return {
            k: ("<redacted>" if any(t in k.lower() for t in _REDACT_TOKENS) else redact(v))
            for k, v in value.items()
        }
    if isinstance(value, list):
        return [redact(item) for item in value]
    if isinstance(value, str):
        return redact_text(value)
    return value


def pg_field_meta(obs: dict[str, Any]) -> list[dict[str, Any]]:
    """Extract full PostgreSQL RowDescription / PQf* field metadata."""
    return [
        {
            "name": f["name"],
            "oid": f["oid"],
            "size": f["size"],
            "mod": f["mod"],
            "format": f["format"],
            "table": f["table"],
            "attribute": f["attribute"],
        }
        for f in obs.get("fields", [])
    ]


def mysql_col_meta(res: dict[str, Any]) -> list[dict[str, Any]]:
    """Extract full MySQL ColumnDefinition41 metadata."""
    return [
        {
            "catalog": c["catalog"],
            "schema": c["schema"],
            "table": c["table"],
            "org_table": c["org_table"],
            "name": c["name"],
            "org_name": c["org_name"],
            "type_code": c["type_code"],
            "flags": c["flags"],
            "charset": c["charset"],
            "length": c["length"],
            "decimals": c["decimals"],
        }
        for c in res.get("columns", [])
    ]


def _read_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError(f"unexpected EOF reading {n} bytes (got {len(buf)})")
        buf.extend(chunk)
    return bytes(buf)


def _read_lenenc_int(data: bytes, pos: int) -> tuple[int, int]:
    first = data[pos]
    if first < 0xFB:
        return first, pos + 1
    if first == 0xFC:
        return struct.unpack_from("<H", data, pos + 1)[0], pos + 3
    if first == 0xFD:
        b = data[pos + 1 : pos + 4]
        return b[0] | (b[1] << 8) | (b[2] << 16), pos + 4
    if first == 0xFE:
        return struct.unpack_from("<Q", data, pos + 1)[0], pos + 9
    raise ValueError(f"unexpected lenenc prefix 0x{first:02x} at offset {pos}")


def _encode_lenenc_int(val: int) -> bytes:
    if val < 0xFB:
        return bytes([val])
    if val < (1 << 16):
        return b"\xfc" + struct.pack("<H", val)
    if val < (1 << 24):
        return b"\xfd" + bytes([val & 0xFF, (val >> 8) & 0xFF, (val >> 16) & 0xFF])
    return b"\xfe" + struct.pack("<Q", val)


def _read_lenenc_bytes(data: bytes, pos: int) -> tuple[bytes | None, int]:
    if data[pos] == 0xFB:
        return None, pos + 1
    length, pos = _read_lenenc_int(data, pos)
    return data[pos : pos + length], pos + length


def _read_lenenc_str(data: bytes, pos: int) -> tuple[str, int]:
    raw, pos = _read_lenenc_bytes(data, pos)
    if raw is None:
        return "", pos
    return raw.decode("utf-8", errors="replace"), pos


class MysqlWireClient:
    """Real TCP MySQL protocol client preserving full ColumnDefinition41 metadata and prepared statements."""

    def __init__(
        self,
        host: str,
        port: int,
        user: str = "root",
        password: str = "",
        database: str = "",
        timeout: float = 15.0,
    ) -> None:
        self.host = host
        self.port = int(port)
        self.user = user
        self.database = database
        self.sock: socket.socket | None = socket.create_connection((host, self.port), timeout=timeout)
        self.sock.settimeout(timeout)
        self.server_version = ""
        self.connection_id = 0
        self.server_capabilities = 0
        self.server_status = 0
        self._handshake(user, password, database)

    def _read_packet(self) -> tuple[int, bytes]:
        assert self.sock is not None, "MySQL socket is closed"
        header = _read_exact(self.sock, 4)
        length = header[0] | (header[1] << 8) | (header[2] << 16)
        seq = header[3]
        body = _read_exact(self.sock, length) if length else b""
        if length == 0xFFFFFF:
            chunks = [body]
            while True:
                h2 = _read_exact(self.sock, 4)
                l2 = h2[0] | (h2[1] << 8) | (h2[2] << 16)
                seq = h2[3]
                c2 = _read_exact(self.sock, l2) if l2 else b""
                chunks.append(c2)
                if l2 < 0xFFFFFF:
                    break
            body = b"".join(chunks)
        return seq, body

    def _write_packet(self, seq: int, body: bytes) -> None:
        assert self.sock is not None, "MySQL socket is closed"
        n = len(body)
        header = bytes([n & 0xFF, (n >> 8) & 0xFF, (n >> 16) & 0xFF, seq & 0xFF])
        self.sock.sendall(header + body)

    def _handshake(self, user: str, password: str, database: str) -> None:
        _seq, pkt = self._read_packet()
        if not pkt or pkt[0] != 10:
            raise RuntimeError(f"unexpected MySQL handshake header: {pkt[:8]!r}")
        pos = 1
        end = pkt.index(0, pos)
        self.server_version = pkt[pos:end].decode("utf-8", errors="replace")
        pos = end + 1
        self.connection_id = struct.unpack_from("<I", pkt, pos)[0]
        pos += 4
        salt1 = pkt[pos : pos + 8]
        pos += 9  # 8 salt + 1 filler
        cap_lo = struct.unpack_from("<H", pkt, pos)[0]
        pos += 2
        cap_hi = 0
        auth_plugin = "mysql_native_password"
        salt2 = b""
        if pos < len(pkt):
            _charset = pkt[pos]
            pos += 1
            self.server_status = struct.unpack_from("<H", pkt, pos)[0]
            pos += 2
            cap_hi = struct.unpack_from("<H", pkt, pos)[0]
            pos += 2
            auth_len = pkt[pos]
            pos += 1
            pos += 10  # reserved
            if (cap_lo | (cap_hi << 16)) & (1 << 15):  # CLIENT_SECURE_CONNECTION
                salt2_len = max(13, auth_len - 8)
                salt2 = pkt[pos : pos + salt2_len].rstrip(b"\x00")
                pos += salt2_len
            if pos < len(pkt):
                z = pkt.find(b"\x00", pos)
                auth_plugin = (pkt[pos:z] if z != -1 else pkt[pos:]).decode("ascii", errors="replace")
        self.server_capabilities = cap_lo | (cap_hi << 16)

        client_caps = (1 << 9) | (1 << 15) | (1 << 19)  # PROTOCOL_41 | SECURE_CONNECTION | PLUGIN_AUTH
        if database:
            client_caps |= 1 << 3  # CLIENT_CONNECT_WITH_DB
        auth_resp = b""
        if password:
            import hashlib

            salt = (salt1 + salt2)[:20]
            h1 = hashlib.sha1(password.encode("utf-8")).digest()
            h2 = hashlib.sha1(h1).digest()
            h3 = hashlib.sha1(salt + h2).digest()
            auth_resp = bytes(a ^ b for a, b in zip(h1, h3))
        out = bytearray()
        out.extend(struct.pack("<II", client_caps, 64 << 20))
        out.append(45)  # utf8mb4
        out.extend(b"\x00" * 23)
        out.extend(user.encode("utf-8") + b"\x00")
        out.append(len(auth_resp))
        out.extend(auth_resp)
        if database:
            out.extend(database.encode("utf-8") + b"\x00")
        out.extend(auth_plugin.encode("ascii") + b"\x00")
        self._write_packet(1, bytes(out))
        seq, reply = self._read_packet()
        # Handle MySQL 8.0 AuthSwitchRequest (0xFE) cleanly (e.g. caching_sha2_password).
        if reply and reply[0] == 0xFE:
            z = reply.find(b"\x00", 1)
            sw_plugin = (
                reply[1:z].decode("ascii", errors="replace") if z != -1 else ""
            )
            sw_salt = reply[z + 1 :].rstrip(b"\x00") if z != -1 else b""
            sw_resp = b""
            if password:
                import hashlib

                if sw_plugin == "caching_sha2_password":
                    p1 = hashlib.sha256(password.encode("utf-8")).digest()
                    p2 = hashlib.sha256(p1).digest()
                    p3 = hashlib.sha256(p2 + sw_salt[:20]).digest()
                    sw_resp = bytes(a ^ b for a, b in zip(p1, p3))
                else:
                    h1 = hashlib.sha1(password.encode("utf-8")).digest()
                    h2 = hashlib.sha1(h1).digest()
                    h3 = hashlib.sha1(sw_salt[:20] + h2).digest()
                    sw_resp = bytes(a ^ b for a, b in zip(h1, h3))
            self._write_packet(seq + 1, sw_resp)
            seq, reply = self._read_packet()
        # Handle MySQL 8.0 caching_sha2_password fast-auth success (0x01 0x03) followed by OK packet.
        if reply == b"\x01\x03":
            _seq, reply = self._read_packet()
        if not reply or reply[0] != 0x00:
            err = self._parse_err(reply)
            raise RuntimeError(f"MySQL handshake failed: {redact(err)}")

    @staticmethod
    def _parse_err(pkt: bytes) -> dict[str, Any]:
        if len(pkt) < 3 or pkt[0] != 0xFF:
            return {"ok": False, "error_code": -1, "sqlstate": "", "message": repr(pkt)}
        code = struct.unpack_from("<H", pkt, 1)[0]
        pos = 3
        sqlstate = ""
        if pos < len(pkt) and pkt[pos] == ord("#") and pos + 6 <= len(pkt):
            sqlstate = pkt[pos + 1 : pos + 6].decode("ascii", errors="replace")
            pos += 6
        message = pkt[pos:].decode("utf-8", errors="replace")
        return {
            "ok": False,
            "error_code": code,
            "sqlstate": sqlstate,
            "message": message,
            "columns": [],
            "rows": [],
            "affected_rows": 0,
            "status_flags": 0,
            "warnings": 0,
        }

    @staticmethod
    def _parse_ok(pkt: bytes) -> dict[str, Any]:
        pos = 1
        affected_rows, pos = _read_lenenc_int(pkt, pos)
        last_insert_id, pos = _read_lenenc_int(pkt, pos)
        status_flags = 0
        warnings = 0
        if pos + 4 <= len(pkt):
            status_flags, warnings = struct.unpack_from("<HH", pkt, pos)
            pos += 4
        info = pkt[pos:].decode("utf-8", errors="replace") if pos < len(pkt) else ""
        return {
            "ok": True,
            "affected_rows": affected_rows,
            "last_insert_id": last_insert_id,
            "status_flags": status_flags,
            "warnings": warnings,
            "info": info,
            "columns": [],
            "rows": [],
            "error_code": 0,
            "sqlstate": "",
            "message": "",
        }

    @staticmethod
    def _parse_column_def(pkt: bytes) -> dict[str, Any]:
        pos = 0
        catalog, pos = _read_lenenc_str(pkt, pos)
        schema, pos = _read_lenenc_str(pkt, pos)
        table, pos = _read_lenenc_str(pkt, pos)
        org_table, pos = _read_lenenc_str(pkt, pos)
        name, pos = _read_lenenc_str(pkt, pos)
        org_name, pos = _read_lenenc_str(pkt, pos)
        _fixed_len, pos = _read_lenenc_int(pkt, pos)
        charset, col_len, type_code, flags, decimals = struct.unpack_from("<HIBHB", pkt, pos)
        return {
            "catalog": catalog,
            "schema": schema,
            "table": table,
            "org_table": org_table,
            "name": name,
            "org_name": org_name,
            "charset": int(charset),
            "length": int(col_len),
            "type_code": int(type_code),
            "flags": int(flags),
            "decimals": int(decimals),
        }

    @staticmethod
    def _is_eof(pkt: bytes) -> bool:
        return len(pkt) < 9 and len(pkt) >= 1 and pkt[0] == 0xFE

    @staticmethod
    def _parse_eof(pkt: bytes) -> tuple[int, int]:
        if len(pkt) >= 5:
            warnings, status_flags = struct.unpack_from("<HH", pkt, 1)
            return int(warnings), int(status_flags)
        return 0, 0

    def query(self, sql: str) -> dict[str, Any]:
        self._write_packet(0, b"\x03" + sql.encode("utf-8"))
        _seq, head = self._read_packet()
        if head[0] == 0xFF:
            res = self._parse_err(head)
            res["sql"] = sql
            return res
        if head[0] == 0x00:
            res = self._parse_ok(head)
            res["sql"] = sql
            return res
        col_count, _ = _read_lenenc_int(head, 0)
        columns: list[dict[str, Any]] = []
        for _ in range(col_count):
            _, cpkt = self._read_packet()
            columns.append(self._parse_column_def(cpkt))
        _, eof1 = self._read_packet()
        assert self._is_eof(eof1), f"expected EOF after column defs for {sql}: {eof1!r}"
        rows: list[list[str | None]] = []
        warnings = 0
        status_flags = 0
        while True:
            _, rpkt = self._read_packet()
            if self._is_eof(rpkt):
                warnings, status_flags = self._parse_eof(rpkt)
                break
            if rpkt[0] == 0xFF:
                res = self._parse_err(rpkt)
                res["sql"] = sql
                res["columns"] = columns
                return res
            pos = 0
            row: list[str | None] = []
            for _ in range(col_count):
                raw, pos = _read_lenenc_bytes(rpkt, pos)
                row.append(None if raw is None else raw.decode("utf-8", errors="replace"))
            rows.append(row)
        return {
            "ok": True,
            "sql": sql,
            "columns": columns,
            "rows": rows,
            "affected_rows": 0,
            "status_flags": status_flags,
            "warnings": warnings,
            "error_code": 0,
            "sqlstate": "",
            "message": "",
        }

    def init_db(self, database: str) -> dict[str, Any]:
        self._write_packet(0, b"\x02" + database.encode("utf-8"))
        _, reply = self._read_packet()
        if reply[0] == 0xFF:
            return self._parse_err(reply)
        return self._parse_ok(reply)

    def ping(self) -> dict[str, Any]:
        self._write_packet(0, b"\x0e")
        _, reply = self._read_packet()
        if reply[0] == 0xFF:
            return self._parse_err(reply)
        return self._parse_ok(reply)

    def stmt_prepare(self, sql: str) -> dict[str, Any]:
        self._write_packet(0, b"\x16" + sql.encode("utf-8"))
        _, head = self._read_packet()
        if head[0] == 0xFF:
            res = self._parse_err(head)
            res["sql"] = sql
            return res
        assert head[0] == 0x00 and len(head) >= 12, f"unexpected COM_STMT_PREPARE reply: {head!r}"
        stmt_id, num_cols, num_params, _filler, warnings = struct.unpack_from("<IHHBH", head, 1)
        param_defs: list[dict[str, Any]] = []
        if num_params > 0:
            for _ in range(num_params):
                _, ppkt = self._read_packet()
                param_defs.append(self._parse_column_def(ppkt))
            _, eof_p = self._read_packet()
            assert self._is_eof(eof_p), f"expected EOF after param defs: {eof_p!r}"
        col_defs: list[dict[str, Any]] = []
        if num_cols > 0:
            for _ in range(num_cols):
                _, cpkt = self._read_packet()
                col_defs.append(self._parse_column_def(cpkt))
            _, eof_c = self._read_packet()
            assert self._is_eof(eof_c), f"expected EOF after column defs: {eof_c!r}"
        return {
            "ok": True,
            "sql": sql,
            "stmt_id": int(stmt_id),
            "num_columns": int(num_cols),
            "num_params": int(num_params),
            "param_defs": param_defs,
            "column_defs": col_defs,
            "warnings": int(warnings),
            "error_code": 0,
            "sqlstate": "",
            "message": "",
        }

    @staticmethod
    def _decode_binary_cell(data: bytes, pos: int, col: dict[str, Any]) -> tuple[str, int]:
        tp = col["type_code"]
        unsigned = bool(col["flags"] & MYSQL_UNSIGNED_FLAG)
        if tp == MYSQL_TYPE_TINY:
            fmt = "<B" if unsigned else "<b"
            val = struct.unpack_from(fmt, data, pos)[0]
            return str(val), pos + 1
        if tp == MYSQL_TYPE_SHORT:
            fmt = "<H" if unsigned else "<h"
            val = struct.unpack_from(fmt, data, pos)[0]
            return str(val), pos + 2
        if tp in (MYSQL_TYPE_LONG, MYSQL_TYPE_INT24):
            fmt = "<I" if unsigned else "<i"
            val = struct.unpack_from(fmt, data, pos)[0]
            return str(val), pos + 4
        if tp == MYSQL_TYPE_LONGLONG:
            fmt = "<Q" if unsigned else "<q"
            val = struct.unpack_from(fmt, data, pos)[0]
            return str(val), pos + 8
        if tp == MYSQL_TYPE_FLOAT:
            val = struct.unpack_from("<f", data, pos)[0]
            return str(val), pos + 4
        if tp == MYSQL_TYPE_DOUBLE:
            val = struct.unpack_from("<d", data, pos)[0]
            return str(val), pos + 8
        if tp in (MYSQL_TYPE_TIMESTAMP, MYSQL_TYPE_DATETIME, MYSQL_TYPE_DATE):
            ln = data[pos]
            pos += 1
            if ln == 0:
                return "0000-00-00 00:00:00", pos
            year, month, day = struct.unpack_from("<HBB", data, pos)
            if ln == 4:
                return f"{year:04d}-{month:02d}-{day:02d}", pos + 4
            hour, minute, second = struct.unpack_from("<BBB", data, pos + 4)
            if ln == 7:
                return f"{year:04d}-{month:02d}-{day:02d} {hour:02d}:{minute:02d}:{second:02d}", pos + 7
            micro = struct.unpack_from("<I", data, pos + 7)[0]
            return (
                f"{year:04d}-{month:02d}-{day:02d} {hour:02d}:{minute:02d}:{second:02d}.{micro:06d}",
                pos + ln,
            )
        # String / var_string / decimal / blob
        raw, pos = _read_lenenc_bytes(data, pos)
        if raw is None:
            return "", pos
        return raw.decode("utf-8", errors="replace"), pos

    def stmt_execute(
        self,
        stmt_id: int,
        params: list[tuple[int, Any]] | None = None,
    ) -> dict[str, Any]:
        param_list = list(params) if params else []
        payload = bytearray()
        payload.append(0x17)  # COM_STMT_EXECUTE
        payload.extend(struct.pack("<IBI", int(stmt_id), 0, 1))  # flags=0, iteration_count=1
        if param_list:
            null_bitmap_len = (len(param_list) + 7) // 8
            null_bitmap = bytearray(null_bitmap_len)
            types_buf = bytearray()
            vals_buf = bytearray()
            for idx, (tp, val) in enumerate(param_list):
                if val is None:
                    null_bitmap[idx // 8] |= 1 << (idx % 8)
                    types_buf.extend(struct.pack("<BB", int(tp), 0))
                else:
                    types_buf.extend(struct.pack("<BB", int(tp), 0))
                    if tp == MYSQL_TYPE_LONG:
                        vals_buf.extend(struct.pack("<i", int(val)))
                    elif tp == MYSQL_TYPE_LONGLONG:
                        vals_buf.extend(struct.pack("<q", int(val)))
                    elif tp == MYSQL_TYPE_SHORT:
                        vals_buf.extend(struct.pack("<h", int(val)))
                    elif tp == MYSQL_TYPE_TINY:
                        vals_buf.extend(struct.pack("<b", int(val)))
                    elif tp in (MYSQL_TYPE_STRING, MYSQL_TYPE_VAR_STRING, MYSQL_TYPE_VARCHAR):
                        raw = val.encode("utf-8") if isinstance(val, str) else bytes(val)
                        vals_buf.extend(_encode_lenenc_int(len(raw)) + raw)
                    else:
                        raw = str(val).encode("utf-8")
                        vals_buf.extend(_encode_lenenc_int(len(raw)) + raw)
            payload.extend(null_bitmap)
            payload.append(1)  # new_params_bound_flag
            payload.extend(types_buf)
            payload.extend(vals_buf)
        self._write_packet(0, bytes(payload))
        _, head = self._read_packet()
        if head[0] == 0xFF:
            res = self._parse_err(head)
            res["stmt_id"] = stmt_id
            return res
        if head[0] == 0x00:
            res = self._parse_ok(head)
            res["stmt_id"] = stmt_id
            return res
        col_count, _ = _read_lenenc_int(head, 0)
        columns: list[dict[str, Any]] = []
        for _ in range(col_count):
            _, cpkt = self._read_packet()
            columns.append(self._parse_column_def(cpkt))
        _, eof1 = self._read_packet()
        assert self._is_eof(eof1), f"expected EOF after binary column defs: {eof1!r}"
        rows: list[list[str | None]] = []
        warnings = 0
        status_flags = 0
        null_bitmap_len = (col_count + 7 + 2) // 8
        while True:
            _, rpkt = self._read_packet()
            if self._is_eof(rpkt):
                warnings, status_flags = self._parse_eof(rpkt)
                break
            if rpkt[0] == 0xFF:
                res = self._parse_err(rpkt)
                res["stmt_id"] = stmt_id
                res["columns"] = columns
                return res
            assert rpkt[0] == 0x00, f"expected binary row header 0x00, got {rpkt[:4]!r}"
            null_bitmap = rpkt[1 : 1 + null_bitmap_len]
            pos = 1 + null_bitmap_len
            row: list[str | None] = []
            for idx, col in enumerate(columns):
                bit_pos = idx + 2
                if null_bitmap[bit_pos // 8] & (1 << (bit_pos % 8)):
                    row.append(None)
                else:
                    val, pos = self._decode_binary_cell(rpkt, pos, col)
                    row.append(val)
            rows.append(row)
        return {
            "ok": True,
            "stmt_id": stmt_id,
            "columns": columns,
            "rows": rows,
            "affected_rows": 0,
            "status_flags": status_flags,
            "warnings": warnings,
            "error_code": 0,
            "sqlstate": "",
            "message": "",
        }

    def stmt_close(self, stmt_id: int) -> None:
        self._write_packet(0, b"\x19" + struct.pack("<I", int(stmt_id)))

    def quit(self) -> None:
        if self.sock is not None:
            try:
                self._write_packet(0, b"\x01")
            except OSError:
                pass
            try:
                self.sock.close()
            except OSError:
                pass
            self.sock = None


def parse_coexist_args() -> tuple[int, int, str, str, Path, int]:
    if len(sys.argv) < 7:
        raise SystemExit(
            "usage: <script> <pg_port> <mysql_port> <db_d> <db_e> <evidence_dir> <server_pid>"
        )
    return (
        int(sys.argv[1]),
        int(sys.argv[2]),
        sys.argv[3],
        sys.argv[4],
        Path(sys.argv[5]),
        int(sys.argv[6]),
    )


class CoexistHarness:
    """Dual-entry (PostgreSQL libpq + MySQL wire) coexistence acceptance harness."""

    def __init__(
        self,
        task_id: str,
        pg_port: int,
        mysql_port: int,
        db_d: str,
        db_e: str,
        evidence_dir: Path,
        server_pid: int,
    ) -> None:
        self.task_id = task_id
        self.rust_task_id = os.environ.get("PG20_TASK_ID", "").strip() or task_id
        self.git_sha = os.environ.get("PG20_GIT_SHA", "unknown")
        self.git_dirty = os.environ.get("PG20_GIT_DIRTY", "unknown")
        self.storage_mode = os.environ.get("PG20_STORAGE_MODE", "CreateAnalyzeSession")
        self.pg_port = pg_port
        self.mysql_port = mysql_port
        self.db_d = db_d
        self.db_e = db_e
        self.evidence_dir = evidence_dir
        self.server_pid = server_pid
        self.pq = LibpqClient()
        self._pg_conns: list[Any] = []
        self._raw_wires: list[RawPgWire] = []
        self._mysql_conns: list[MysqlWireClient] = []
        self.passed_cases: list[str] = []
        self.raw_case_records: list[str] = []
        self.duplicate_case_ids: list[str] = []
        self.case_records: dict[str, dict[str, Any]] = {}
        self.stage_events: list[dict[str, Any]] = []
        self.assertion_count: int = 0
        self.unverified: list[str] = []
        self.cleanup_errors: list[str] = []
        self.reference_info: dict[str, Any] = {}
        self.reference_classification: dict[str, dict[str, Any]] = {
            "pg": {
                "status": "missing",
                "target_version_num": "180006",
                "observed_version_num": "",
                "replayed_cases": [],
                "gap_reason": "PG18_REFERENCE_DSN not checked",
            },
            "mysql": {
                "status": "missing",
                "observed_version": "",
                "replayed_cases": [],
                "gap_reason": "MYSQL8_REFERENCE_HOST/PORT not checked",
            },
        }
        self.evidence_dir.mkdir(parents=True, exist_ok=True)
        self._events_path = self.evidence_dir / "events.jsonl"
        self._summary_path = self.evidence_dir / "summary.json"
        if self._events_path.exists() or self._summary_path.exists():
            raise RuntimeError(
                f"refusing to reuse non-empty evidence directory: {self.evidence_dir}"
            )

    def __enter__(self) -> "CoexistHarness":
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        for conn in list(self._pg_conns):
            try:
                self.pq.finish(conn)
            except Exception as err:
                self.cleanup_errors.append(f"pg_finish: {redact_text(str(err))}")
        self._pg_conns.clear()
        for wire in list(self._raw_wires):
            try:
                wire.close()
            except Exception as err:
                self.cleanup_errors.append(f"raw_wire_close: {redact_text(str(err))}")
        self._raw_wires.clear()
        for m in list(self._mysql_conns):
            try:
                m.quit()
            except Exception as err:
                self.cleanup_errors.append(f"mysql_quit: {redact_text(str(err))}")
        self._mysql_conns.clear()

        pg_cls = self.reference_classification["pg"]
        my_cls = self.reference_classification["mysql"]
        if pg_cls["status"] == "version_probe_only":
            gap = "pg18_reference_replay (version probe only; no differential replay executed)"
            pg_cls["gap_reason"] = gap
            if gap not in self.unverified:
                self.unverified.append(gap)
        if my_cls["status"] == "version_probe_only":
            gap = "mysql_reference_replay (version probe only; no differential replay executed)"
            my_cls["gap_reason"] = gap
            if gap not in self.unverified:
                self.unverified.append(gap)

        business_cases = [
            rec for rec in self.case_records.values() if rec["category"] == "business"
        ]
        local_passed_unique = sum(1 for rec in business_cases if rec["local_passed"])
        reference_replayed_unique = sum(
            1 for rec in business_cases if rec["local_passed"] and rec["reference_replayed"]
        )
        non_target_pg_diff_and_cleanup_unique = sum(
            1
            for rec in business_cases
            if rec["local_passed"]
            and rec["reference_replayed"]
            and rec["cleanup_verified"]
            and len(self.cleanup_errors) == 0
        )
        exact_refs_ready = (
            pg_cls["status"] == "exact_replayed"
            and pg_cls["observed_version_num"] == "180006"
            and my_cls["status"] == "replayed"
            and len(self.cleanup_errors) == 0
        )
        full_diff_and_cleanup_unique = (
            sum(
                1
                for rec in business_cases
                if rec["local_passed"]
                and rec["exact_reference_replayed"]
                and rec["cleanup_verified"]
            )
            if exact_refs_ready
            else 0
        )

        categories: dict[str, list[str]] = {}
        for cid, rec in self.case_records.items():
            categories.setdefault(rec["category"], []).append(cid)

        gaps = list(dict.fromkeys(self.unverified))
        summary = {
            "task_id": self.task_id,
            "rust_task_id": self.rust_task_id,
            "server_pid": self.server_pid,
            "pg_port": self.pg_port,
            "mysql_port": self.mysql_port,
            "db_d": self.db_d,
            "db_e": self.db_e,
            "libpq_version": self.pq.lib_version(),
            "libpq_library": os.environ.get("PG_LIBPQ_LIBRARY", ""),
            "environment": {
                "git_sha": self.git_sha,
                "git_dirty": self.git_dirty,
                "storage_mode": self.storage_mode,
                "evidence_dir": str(self.evidence_dir),
            },
            "passed": len(self.passed_cases),
            "unique": len(set(self.passed_cases)),
            "raw_case_records": len(self.raw_case_records),
            "duplicate_case_ids": self.duplicate_case_ids,
            "business_unique": len(business_cases),
            "local_passed_unique": local_passed_unique,
            "reference_replayed_unique": reference_replayed_unique,
            "non_target_pg_diff_and_cleanup_unique": non_target_pg_diff_and_cleanup_unique,
            "full_diff_and_cleanup_unique": full_diff_and_cleanup_unique,
            "stage_event_count": len(self.stage_events),
            "assertion_count": self.assertion_count,
            "case_ids": self.passed_cases,
            "cases_by_category": categories,
            "unverified": gaps,
            "gaps": gaps,
            "reference_info": redact(self.reference_info),
            "reference_classification": redact(self.reference_classification),
            "cleanup_errors": self.cleanup_errors,
            "failed": exc is not None,
            "first_error": redact_text(f"{exc_type.__name__}: {exc}") if exc is not None else "",
        }
        self._summary_path.write_text(
            json.dumps(redact(summary), indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )

    def protocol_modes(self) -> list[tuple[str, dict[str, str]]]:
        modes: list[tuple[str, dict[str, str]]] = [("default", {})]
        if self.pq.lib_version() >= 180000:
            modes.extend(
                [
                    ("3.0", {"min_protocol_version": "3.0", "max_protocol_version": "3.0"}),
                    ("3.2", {"min_protocol_version": "3.2", "max_protocol_version": "3.2"}),
                ]
            )
        return modes

    def open_pg(
        self,
        dbname: str | None = None,
        extra_params: dict[str, str] | None = None,
    ) -> Any:
        keys = ["host", "port", "user", "dbname", "sslmode", "gssencmode", "connect_timeout"]
        vals = ["127.0.0.1", str(self.pg_port), "root", dbname or self.db_d, "disable", "disable", "5"]
        if extra_params:
            for k, v in extra_params.items():
                keys.append(k)
                vals.append(v)
        conn = self.pq.connect_params(keys, vals)
        assert conn and self.pq.status(conn) == CONNECTION_OK, (
            f"PG connect failed: {self.pq.error_message(conn) if conn else 'NULL'}"
        )
        self._pg_conns.append(conn)
        return conn

    def close_pg(self, conn: Any) -> None:
        if conn in self._pg_conns:
            self._pg_conns.remove(conn)
        self.pq.finish(conn)

    def open_pg_wire(
        self,
        dbname: str | None = None,
        version: int = PROTOCOL_VERSION_32,
        extra_params: list[tuple[str, str]] | None = None,
    ) -> RawPgWire:
        wire = RawPgWire("127.0.0.1", self.pg_port, timeout=15.0)
        params = [("user", "root"), ("database", dbname or self.db_d)]
        if extra_params:
            params.extend(extra_params)
        wire.send_startup(version, params)
        msgs = wire.read_until_ready()
        assert msgs and msgs[-1] == (b"Z", b"I"), f"raw PG startup failed: {msgs!r}"
        self._raw_wires.append(wire)
        return wire

    def close_pg_wire(self, wire: RawPgWire, graceful: bool = True) -> None:
        if wire in self._raw_wires:
            self._raw_wires.remove(wire)
        if graceful:
            try:
                wire.send_msg(b"X", b"")
            except OSError:
                pass
        wire.close()

    def open_mysql(self, database: str | None = None) -> MysqlWireClient:
        client = MysqlWireClient("127.0.0.1", self.mysql_port, "root", "", database or "")
        self._mysql_conns.append(client)
        return client

    def close_mysql(self, client: MysqlWireClient) -> None:
        if client in self._mysql_conns:
            self._mysql_conns.remove(client)
        client.quit()

    def pg_tx_status(self, conn: Any) -> str:
        return TX_STATUS_CHAR.get(self.pq.transaction_status(conn), "?")

    def pg_exec(self, conn: Any, sql: str) -> dict[str, Any]:
        return observe(self.pq, self.pq.exec_simple(conn, sql))

    def pg_exec_ok(self, conn: Any, sql: str) -> dict[str, Any]:
        obs = self.pg_exec(conn, sql)
        assert obs["status"] in (PGRES_COMMAND_OK, PGRES_TUPLES_OK), (sql, obs)
        return obs

    def pg_exec_err(
        self, conn: Any, sql: str, expected_sqlstate: str | None = None
    ) -> dict[str, Any]:
        obs = self.pg_exec(conn, sql)
        assert obs["status"] == PGRES_FATAL_ERROR, (sql, obs)
        if expected_sqlstate is not None:
            assert obs["errors"]["C"] == expected_sqlstate, (sql, expected_sqlstate, obs)
        return obs

    def pg_exec_params(
        self,
        conn: Any,
        sql: str,
        param_types: list[int] | None = None,
        param_values: list[str | bytes | None] | None = None,
        param_formats: list[int] | None = None,
        result_format: int = 0,
    ) -> dict[str, Any]:
        return observe(
            self.pq,
            self.pq.exec_params(
                conn,
                sql,
                param_types=param_types,
                param_values=param_values,
                param_formats=param_formats,
                result_format=result_format,
            ),
        )

    def pg_prepare(
        self,
        conn: Any,
        name: str,
        sql: str,
        param_types: list[int] | None = None,
    ) -> dict[str, Any]:
        return observe(self.pq, self.pq.prepare(conn, name, sql, param_types=param_types))

    def pg_describe_prepared(self, conn: Any, name: str) -> dict[str, Any]:
        return observe(self.pq, self.pq.describe_prepared(conn, name))

    def pg_exec_prepared(
        self,
        conn: Any,
        name: str,
        param_values: list[str | bytes | None] | None = None,
        param_formats: list[int] | None = None,
        result_format: int = 0,
    ) -> dict[str, Any]:
        return observe(
            self.pq,
            self.pq.exec_prepared(
                conn,
                name,
                param_values=param_values,
                param_formats=param_formats,
                result_format=result_format,
            ),
        )

    def mysql_ok(self, client: MysqlWireClient, sql: str) -> dict[str, Any]:
        res = client.query(sql)
        assert res["ok"], (sql, res)
        return res

    def mysql_err(
        self,
        client: MysqlWireClient,
        sql: str,
        expected_code: int | None = None,
        expected_sqlstate: str | None = None,
    ) -> dict[str, Any]:
        res = client.query(sql)
        assert not res["ok"], (sql, res)
        if expected_code is not None:
            assert res["error_code"] == expected_code, (sql, expected_code, res)
        if expected_sqlstate is not None:
            assert res["sqlstate"] == expected_sqlstate, (sql, expected_sqlstate, res)
        return res

    def configure_rc_isolation(self, pg_conn: Any, mysql_conn: MysqlWireClient) -> None:
        self.pg_exec_ok(pg_conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        pg_iso = self.pg_exec_ok(pg_conn, "SHOW transaction_isolation")
        assert pg_iso["rows_text"] == [["read committed"]], pg_iso

        self.mysql_ok(mysql_conn, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
        self.mysql_ok(mysql_conn, "SET autocommit = 1")
        my_iso = self.mysql_ok(
            mysql_conn, "SELECT @@transaction_isolation, @@autocommit"
        )
        assert my_iso["rows"] == [["READ-COMMITTED", "1"]], my_iso

    def reset_business_rows(
        self,
        mysql_conn: MysqlWireClient,
        d_val: int = 10,
        e_val: int = 90,
        table: str = "t",
    ) -> None:
        self.mysql_ok(mysql_conn, f"UPDATE `{self.db_d}`.`{table}` SET v = {d_val} WHERE id = 1")
        self.mysql_ok(mysql_conn, f"UPDATE `{self.db_e}`.`{table}` SET v = {e_val} WHERE id = 1")

    def check(self, condition: bool, message: str = "") -> None:
        """Count and evaluate an assertion so summary.json carries real assertion counts."""
        self.assertion_count += 1
        assert condition, redact_text(str(message))

    def capture_pg_session_context(self, pg_conn: Any) -> dict[str, Any]:
        """Capture full PostgreSQL session identity, encoding, timezone, search_path, and isolation."""
        ctx_row = self.pg_exec_ok(
            pg_conn,
            "SELECT current_database(), current_schema(), current_user",
        )["rows_text"][0]
        iso = self.pg_exec_ok(pg_conn, "SHOW transaction_isolation")["rows_text"][0][0]
        sp = self.pg_exec_ok(pg_conn, "SHOW search_path")["rows_text"][0][0]
        tz = self.pg_exec_ok(pg_conn, "SHOW TimeZone")["rows_text"][0][0]
        enc = self.pg_exec_ok(pg_conn, "SHOW client_encoding")["rows_text"][0][0]
        srv_enc = self.pq.parameter_status(pg_conn, "server_encoding") or ""
        return {
            "backend_pid": self.pq.backend_pid(pg_conn),
            "db": self.pq.db(pg_conn),
            "user": self.pq.user(pg_conn),
            "current_database": ctx_row[0],
            "current_schema": ctx_row[1],
            "current_user": ctx_row[2],
            "protocol_version": self.pq.protocol_version(pg_conn),
            "server_version": self.pq.server_version(pg_conn),
            "transaction_isolation": iso,
            "search_path": sp,
            "timezone": tz,
            "client_encoding": enc,
            "server_encoding": srv_enc,
            "tx_status": self.pg_tx_status(pg_conn),
        }

    def capture_mysql_session_context(self, mysql_conn: MysqlWireClient) -> dict[str, Any]:
        """Capture full MySQL session identity, role, encoding, timezone, sql_mode, and isolation."""
        row = self.mysql_ok(
            mysql_conn,
            "SELECT CURRENT_USER(), DATABASE(), @@transaction_isolation, @@autocommit, "
            "@@sql_mode, @@time_zone, @@character_set_client, @@character_set_connection, "
            "@@character_set_results",
        )
        vals = row["rows"][0]
        return {
            "connection_id": mysql_conn.connection_id,
            "server_version": mysql_conn.server_version,
            "current_user": vals[0],
            "database": vals[1],
            "transaction_isolation": vals[2],
            "autocommit": vals[3],
            "sql_mode": vals[4],
            "time_zone": vals[5],
            "character_set_client": vals[6],
            "character_set_connection": vals[7],
            "character_set_results": vals[8],
            "status_flags": row["status_flags"],
            "warnings": row["warnings"],
        }

    def pg_read_ordered_rows(
        self, pg_conn: Any, qualified_table: str = "public.t"
    ) -> dict[str, Any]:
        """Read full ordered `SELECT id, v FROM <table> ORDER BY id` with complete PG metadata."""
        sql = f"SELECT id, v FROM {qualified_table} ORDER BY id"
        obs = self.pg_exec_ok(pg_conn, sql)
        return {
            "sql": sql,
            "rows_text": obs["rows_text"],
            "rows_hex": obs["rows"],
            "row_count": len(obs["rows_text"]),
            "col_count": len(obs["fields"]),
            "command": obs["command"],
            "cmd_tuples": obs["cmd_tuples"],
            "fields": pg_field_meta(obs),
            "tx_status": self.pg_tx_status(pg_conn),
        }

    def mysql_read_ordered_rows(
        self,
        mysql_conn: MysqlWireClient,
        db: str | None = None,
        table: str = "t",
    ) -> dict[str, Any]:
        """Read full ordered `SELECT id, v FROM <db>.<table> ORDER BY id` with ColumnDefinition41."""
        target_db = db or self.db_d
        sql = f"SELECT id, v FROM `{target_db}`.`{table}` ORDER BY id"
        res = self.mysql_ok(mysql_conn, sql)
        return {
            "sql": sql,
            "rows": res["rows"],
            "row_count": len(res["rows"]),
            "col_count": len(res["columns"]),
            "columns": mysql_col_meta(res),
            "warnings": res["warnings"],
            "status_flags": res["status_flags"],
        }

    def open_pg_reference(self) -> Any | None:
        dsn = os.environ.get("PG18_REFERENCE_DSN", "").strip()
        if not dsn:
            gap = "pg18_reference (PG18_REFERENCE_DSN not set)"
            self.reference_classification["pg"]["status"] = "missing"
            self.reference_classification["pg"]["gap_reason"] = gap
            if gap not in self.unverified:
                self.unverified.append(gap)
            return None
        conn = self.pq.connect_dsn(dsn)
        if not conn or self.pq.status(conn) != CONNECTION_OK:
            err = redact_text(self.pq.error_message(conn) if conn else "NULL")
            if conn:
                self.pq.finish(conn)
            raise AssertionError(f"PG18 reference connect failed: {err}")
        self._pg_conns.append(conn)
        ver = self.pg_exec_ok(conn, "SELECT version()")["rows_text"][0][0]
        num = self.pg_exec_ok(conn, "SHOW server_version_num")["rows_text"][0][0]
        self.reference_info["pg"] = {
            "version": ver,
            "server_version_num": num,
            "protocol_version": self.pq.protocol_version(conn),
            "libpq_version": self.pq.lib_version(),
        }
        self.reference_classification["pg"]["status"] = "version_probe_only"
        self.reference_classification["pg"]["observed_version_num"] = num
        if num != "180006":
            gap = f"exact_pg18_6_reference (observed server_version_num={num}, target=180006)"
            self.reference_classification["pg"]["gap_reason"] = gap
            if gap not in self.unverified:
                self.unverified.append(gap)
        else:
            self.reference_classification["pg"]["gap_reason"] = ""
        return conn

    def open_pg_reference_extra(self) -> Any | None:
        """Open an additional independent connection to PG18_REFERENCE_DSN (no DSN logged)."""
        dsn = os.environ.get("PG18_REFERENCE_DSN", "").strip()
        if not dsn:
            return None
        conn = self.pq.connect_dsn(dsn)
        if not conn or self.pq.status(conn) != CONNECTION_OK:
            err = redact_text(self.pq.error_message(conn) if conn else "NULL")
            if conn:
                self.pq.finish(conn)
            raise AssertionError(f"PG18 reference extra connect failed: {err}")
        self._pg_conns.append(conn)
        return conn

    def mark_pg_reference_replayed(self, case_id: str) -> bool:
        """Record that real differential replay executed against the PG reference.

        Returns True iff the PG reference matched exact target 180006.
        """
        cls = self.reference_classification["pg"]
        num = cls.get("observed_version_num", "")
        if not num:
            return False
        if case_id not in cls["replayed_cases"]:
            cls["replayed_cases"].append(case_id)
        if num == "180006":
            cls["status"] = "exact_replayed"
            cls["gap_reason"] = ""
            return True
        cls["status"] = "non_target_version_replayed"
        return False

    def open_mysql_reference(self) -> MysqlWireClient | None:
        host = os.environ.get("MYSQL8_REFERENCE_HOST", "").strip()
        port = os.environ.get("MYSQL8_REFERENCE_PORT", "").strip()
        if not host or not port:
            gap = "mysql_reference (MYSQL8_REFERENCE_HOST/PORT not set)"
            self.reference_classification["mysql"]["status"] = "missing"
            self.reference_classification["mysql"]["gap_reason"] = gap
            if gap not in self.unverified:
                self.unverified.append(gap)
            return None
        user = os.environ.get("MYSQL8_REFERENCE_USER", "root")
        password = os.environ.get("MYSQL8_REFERENCE_PASSWORD", "")
        client = MysqlWireClient(host, int(port), user, password)
        self._mysql_conns.append(client)
        ver = self.mysql_ok(client, "SELECT VERSION()")["rows"][0][0]
        self.reference_info["mysql"] = {"version": ver, "handshake": client.server_version}
        self.reference_classification["mysql"]["status"] = "version_probe_only"
        self.reference_classification["mysql"]["observed_version"] = ver
        self.reference_classification["mysql"]["gap_reason"] = ""
        return client

    def open_mysql_reference_extra(self, database: str = "") -> MysqlWireClient | None:
        """Open an additional independent connection to MYSQL8_REFERENCE_HOST/PORT."""
        host = os.environ.get("MYSQL8_REFERENCE_HOST", "").strip()
        port = os.environ.get("MYSQL8_REFERENCE_PORT", "").strip()
        if not host or not port:
            return None
        user = os.environ.get("MYSQL8_REFERENCE_USER", "root")
        password = os.environ.get("MYSQL8_REFERENCE_PASSWORD", "")
        client = MysqlWireClient(host, int(port), user, password, database=database)
        self._mysql_conns.append(client)
        return client

    def mark_mysql_reference_replayed(self, case_id: str) -> bool:
        """Record that real differential replay executed against the MySQL reference."""
        cls = self.reference_classification["mysql"]
        if not cls.get("observed_version"):
            return False
        if case_id not in cls["replayed_cases"]:
            cls["replayed_cases"].append(case_id)
        cls["status"] = "replayed"
        cls["gap_reason"] = ""
        return True

    def record_stage(
        self,
        case_id: str,
        stage: str,
        dialect: str,
        details: dict[str, Any],
        *,
        capability: str = "",
        assertions: int = 0,
    ) -> None:
        """Append a structured stage event to events.jsonl without inflating case counts."""
        if assertions > 0:
            self.assertion_count += assertions
        entry = {
            "event_type": "stage",
            "ts": round(time.time(), 6),
            "task_id": self.task_id,
            "rust_task_id": self.rust_task_id,
            "capability": capability,
            "dialect": dialect,
            "case_id": case_id,
            "stage": stage,
            "details": redact(details),
        }
        self.stage_events.append(entry)
        with self._events_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(entry, ensure_ascii=False) + "\n")

    def record_case(
        self,
        case_id: str,
        details: dict[str, Any],
        *,
        category: str = "business",
        capability: str = "",
        dialect: str = "dual",
        local_passed: bool = True,
        reference_replayed: bool = False,
        exact_reference_replayed: bool = False,
        cleanup_verified: bool = False,
        assertions: int = 0,
    ) -> None:
        if assertions > 0:
            self.assertion_count += assertions
        self.raw_case_records.append(case_id)
        if case_id in self.passed_cases:
            self.duplicate_case_ids.append(case_id)
        else:
            self.passed_cases.append(case_id)
        self.case_records[case_id] = {
            "category": category,
            "capability": capability,
            "dialect": dialect,
            "local_passed": bool(local_passed),
            "reference_replayed": bool(reference_replayed),
            "exact_reference_replayed": bool(exact_reference_replayed),
            "cleanup_verified": bool(cleanup_verified),
        }
        entry = {
            "event_type": "case",
            "ts": round(time.time(), 6),
            "task_id": self.task_id,
            "rust_task_id": self.rust_task_id,
            "category": category,
            "capability": capability,
            "dialect": dialect,
            "case_id": case_id,
            "local_passed": bool(local_passed),
            "reference_replayed": bool(reference_replayed),
            "exact_reference_replayed": bool(exact_reference_replayed),
            "cleanup_verified": bool(cleanup_verified),
            "details": redact(details),
        }
        with self._events_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(entry, ensure_ascii=False) + "\n")

    def mark_cleanup_verified(self, case_ids: list[str] | None = None) -> None:
        """Mark recorded cases as cleanup-verified after independent post-run state check."""
        targets = case_ids if case_ids is not None else list(self.case_records.keys())
        for cid in targets:
            if cid in self.case_records:
                self.case_records[cid]["cleanup_verified"] = True

    def checkpoint(self, name: str) -> None:
        print(f"PG20_CHECKPOINT {name}", flush=True)
        line = sys.stdin.readline()
        assert line.strip() == "continue", f"unexpected checkpoint reply for {name}: {line!r}"


# =============================================================================
# Shared ABS (Tasks 13-17) description assertions & 4-endpoint comparison helpers
# =============================================================================

ABS_PG_INT4_SPEC: dict[str, Any] = {
    "type_name": "int4",
    "sql_type": "integer",
    "oid": OID_INT4,
    "size": 4,
    "mod": -1,
    "pack_fmt": "!i",
}

ABS_PG_INT8_SPEC: dict[str, Any] = {
    "type_name": "int8",
    "sql_type": "bigint",
    "oid": OID_INT8,
    "size": 8,
    "mod": -1,
    "pack_fmt": "!q",
}

ABS_PG_TYPE_SPECS: dict[str, dict[str, Any]] = {
    "int4": ABS_PG_INT4_SPEC,
    "integer": ABS_PG_INT4_SPEC,
    "int8": ABS_PG_INT8_SPEC,
    "bigint": ABS_PG_INT8_SPEC,
}

ABS_PG_FIELD_KEYS: tuple[str, ...] = (
    "name",
    "oid",
    "size",
    "mod",
    "format",
    "table",
    "attribute",
)

ABS_MYSQL_COL_KEYS: tuple[str, ...] = (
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


def abs_pg_spec(type_name: str) -> dict[str, Any]:
    """Return canonical PG type metadata spec for int4/integer or int8/bigint."""
    if type_name not in ABS_PG_TYPE_SPECS:
        raise KeyError(f"unsupported ABS PG type_name: {type_name!r}")
    return ABS_PG_TYPE_SPECS[type_name]


def abs_pg_encode_param(type_name: str, val: int | None, fmt: int) -> str | bytes | None:
    """Encode an integer (or None) as PG text (fmt=0) or big-endian binary (fmt=1) without floats."""
    if val is None:
        return None
    if fmt == 0:
        return str(val)
    if fmt == 1:
        return struct.pack(abs_pg_spec(type_name)["pack_fmt"], val)
    raise ValueError(f"unsupported PG format code: {fmt!r}")


def abs_pg_expected_cell(type_name: str, val: int | None, fmt: int) -> str | None:
    """Return expected cell string (text or lowercase hex for binary) for abs(val) under observe()."""
    if val is None:
        return None
    abs_val = abs(val)
    if fmt == 0:
        return str(abs_val)
    if fmt == 1:
        return struct.pack(abs_pg_spec(type_name)["pack_fmt"], abs_val).hex()
    raise ValueError(f"unsupported PG format code: {fmt!r}")


def abs_normalize_pg_field(field: dict[str, Any]) -> dict[str, Any]:
    """Normalize a PG RowDescription / PQf* field dict to the canonical 7-key tuple."""
    return {k: field[k] for k in ABS_PG_FIELD_KEYS}


def abs_normalize_mysql_column(col: dict[str, Any]) -> dict[str, Any]:
    """Normalize a MySQL ColumnDefinition41 dict to canonical 11 keys plus unsigned flag."""
    out = {k: col[k] for k in ABS_MYSQL_COL_KEYS}
    out["unsigned"] = bool(col["flags"] & MYSQL_UNSIGNED_FLAG)
    return out


def abs_assert_pg_field(
    h: CoexistHarness,
    field: dict[str, Any],
    type_name: str,
    *,
    expected_format: int = 0,
    expected_name: str = "v",
    context: str = "",
) -> dict[str, Any]:
    """Assert full PG RowDescription/libpq field contract for signed ABS expression columns."""
    spec = abs_pg_spec(type_name)
    prefix = f"[{context}] " if context else ""
    h.check(
        field["name"] == expected_name,
        f"{prefix}PG ABS field name mismatch: expected={expected_name!r}, got={field}",
    )
    h.check(
        field["oid"] == spec["oid"],
        f"{prefix}PG ABS field OID mismatch ({type_name}): expected={spec['oid']}, got={field}",
    )
    h.check(
        field["size"] == spec["size"],
        f"{prefix}PG ABS field size/typlen mismatch ({type_name}): expected={spec['size']}, got={field}",
    )
    h.check(
        field["mod"] == spec["mod"],
        f"{prefix}PG ABS field typmod mismatch ({type_name}): expected={spec['mod']}, got={field}",
    )
    h.check(
        field["format"] == expected_format,
        f"{prefix}PG ABS field format mismatch ({type_name}): expected={expected_format}, got={field}",
    )
    h.check(
        field["table"] == 0,
        f"{prefix}PG ABS expression field table OID must be 0: got={field}",
    )
    h.check(
        field["attribute"] == 0,
        f"{prefix}PG ABS expression field attribute num must be 0: got={field}",
    )
    return abs_normalize_pg_field(field)


def abs_is_tidb_plan_cache_skip_warning(row: list[Any]) -> bool:
    """Return True iff a SHOW WARNINGS row is TiDB's TableDual prepared plan-cache skip notice (1105)."""
    return (
        len(row) >= 3
        and str(row[0]) == "Warning"
        and str(row[1]) == "1105"
        and str(row[2]).startswith("skip prepared plan-cache:")
    )


def abs_assert_mysql_column(
    h: CoexistHarness,
    col: dict[str, Any],
    *,
    expected_name: str = "v",
    warnings: int | None = None,
    show_warnings_rows: list[Any] | None = None,
    allow_tidb_plan_cache_skip_warning: bool = False,
    context: str = "",
) -> dict[str, Any]:
    """Assert full MySQL ColumnDefinition41 contract for ABS(CAST(... AS SIGNED))."""
    prefix = f"[{context}] " if context else ""
    h.check(col["catalog"] == "def", f"{prefix}MySQL ABS catalog mismatch: {col}")
    h.check(col["schema"] == "", f"{prefix}MySQL ABS expression schema must be empty: {col}")
    h.check(col["table"] == "", f"{prefix}MySQL ABS expression table must be empty: {col}")
    h.check(col["org_table"] == "", f"{prefix}MySQL ABS expression org_table must be empty: {col}")
    h.check(
        col["name"] == expected_name,
        f"{prefix}MySQL ABS col name mismatch: expected={expected_name!r}, got={col}",
    )
    h.check(col["org_name"] == "", f"{prefix}MySQL ABS expression org_name must be empty: {col}")
    h.check(
        col["type_code"] == MYSQL_TYPE_LONGLONG,
        f"{prefix}MySQL ABS type_code must be BIGINT(8): {col}",
    )
    h.check(
        (col["flags"] & MYSQL_UNSIGNED_FLAG) == 0,
        f"{prefix}MySQL ABS must NOT set UNSIGNED flag: {col}",
    )
    h.check(
        (col["flags"] & MYSQL_BINARY_FLAG) != 0,
        f"{prefix}MySQL ABS numeric column must set BINARY flag (0x80): {col}",
    )
    h.check(col["charset"] == 63, f"{prefix}MySQL ABS charset must be 63 (binary): {col}")
    h.check(col["length"] > 0, f"{prefix}MySQL ABS length must be positive: {col}")
    h.check(col["decimals"] == 0, f"{prefix}MySQL ABS decimals must be 0: {col}")
    if warnings is not None:
        if allow_tidb_plan_cache_skip_warning and warnings > 0:
            h.check(
                show_warnings_rows is not None
                and len(show_warnings_rows) == warnings
                and all(abs_is_tidb_plan_cache_skip_warning(r) for r in show_warnings_rows),
                f"{prefix}MySQL ABS non-plan-cache warning emitted: count={warnings}, rows={show_warnings_rows}",
            )
        else:
            h.check(warnings == 0, f"{prefix}MySQL ABS unexpected warning count: {warnings}")
    if show_warnings_rows is not None:
        if allow_tidb_plan_cache_skip_warning:
            h.check(
                all(abs_is_tidb_plan_cache_skip_warning(r) for r in show_warnings_rows),
                f"{prefix}MySQL ABS unexpected SHOW WARNINGS rows: {show_warnings_rows}",
            )
        else:
            h.check(
                show_warnings_rows == [],
                f"{prefix}MySQL ABS SHOW WARNINGS must be empty: {show_warnings_rows}",
            )
    return abs_normalize_mysql_column(col)


def abs_compare_pg_field_with_ref(
    h: CoexistHarness,
    local_field: dict[str, Any],
    ref_field: dict[str, Any] | None,
    *,
    label: str = "",
) -> dict[str, Any]:
    """Compare local PG ABS RowDescription against PG reference across all 7 wire fields."""
    loc = abs_normalize_pg_field(local_field)
    if ref_field is None:
        return {
            "compared": False,
            "label": label,
            "reason": "pg_reference_missing",
            "local": loc,
        }
    ref = abs_normalize_pg_field(ref_field)
    for k in ABS_PG_FIELD_KEYS:
        h.check(
            loc[k] == ref[k],
            f"PG ABS field '{k}' mismatch ({label}): local={loc[k]!r} ref={ref[k]!r} "
            f"(local={loc}, ref={ref})",
        )
    deltas = {k: {"local": loc[k], "ref": ref[k]} for k in ABS_PG_FIELD_KEYS if loc[k] != ref[k]}
    ver_num = h.reference_info.get("pg", {}).get("server_version_num", "")
    return {
        "compared": True,
        "label": label,
        "server_version_num": ver_num,
        "exact_target_180006": ver_num == "180006",
        "exact_field_match": len(deltas) == 0,
        "local": loc,
        "ref": ref,
        "metadata_deltas": deltas,
    }


def abs_compare_mysql_column_with_ref(
    h: CoexistHarness,
    local_col: dict[str, Any],
    ref_col: dict[str, Any] | None,
    *,
    label: str = "",
    local_warnings: int = 0,
    ref_warnings: int = 0,
    local_show_warnings: list[Any] | None = None,
    allow_tidb_plan_cache_skip_warning: bool = False,
) -> dict[str, Any]:
    """Compare local MySQL ABS ColumnDefinition41 against MySQL reference across all 11 fields.

    Core semantic/wire identity fields (catalog, schema, table, org_table, name, org_name,
    type_code, charset, decimals, unsigned/binary flags) are strictly asserted equal.
    Exact field deltas (e.g., TiDB/AsterSQL display length 22 vs MySQL 8 length 21,
    NOT_NULL_FLAG on prepared params, or TiDB 1105 TableDual plan-cache skip notice) are
    recorded transparently in `metadata_deltas` / `warnings_delta`.
    """
    loc = abs_normalize_mysql_column(local_col)
    if ref_col is None:
        return {
            "compared": False,
            "label": label,
            "reason": "mysql_reference_missing",
            "local": loc,
            "local_warnings": local_warnings,
            "local_show_warnings": local_show_warnings or [],
        }
    ref = abs_normalize_mysql_column(ref_col)
    for k in ("catalog", "schema", "table", "org_table", "name", "org_name", "type_code", "charset", "decimals"):
        h.check(
            loc[k] == ref[k],
            f"MySQL ABS column '{k}' mismatch ({label}): local={loc[k]!r} ref={ref[k]!r} "
            f"(local={loc}, ref={ref})",
        )
    h.check(
        (loc["flags"] & MYSQL_UNSIGNED_FLAG) == 0 and (ref["flags"] & MYSQL_UNSIGNED_FLAG) == 0,
        f"MySQL ABS unsigned flag mismatch ({label}): local={loc['flags']} ref={ref['flags']}",
    )
    h.check(
        (loc["flags"] & MYSQL_BINARY_FLAG) == (ref["flags"] & MYSQL_BINARY_FLAG),
        f"MySQL ABS binary flag mismatch ({label}): local={loc['flags']} ref={ref['flags']}",
    )
    warnings_delta: dict[str, Any] = {}
    if local_warnings != ref_warnings:
        is_allowed_plan_cache_note = (
            allow_tidb_plan_cache_skip_warning
            and ref_warnings == 0
            and local_show_warnings is not None
            and len(local_show_warnings) == local_warnings
            and all(abs_is_tidb_plan_cache_skip_warning(r) for r in local_show_warnings)
        )
        h.check(
            is_allowed_plan_cache_note,
            f"MySQL ABS warning count mismatch ({label}): local={local_warnings} ref={ref_warnings} "
            f"local_show_warnings={local_show_warnings}",
        )
        warnings_delta = {
            "local": local_warnings,
            "ref": ref_warnings,
            "local_show_warnings": local_show_warnings or [],
            "reason": "tidb_table_dual_plan_cache_skip",
        }
    deltas = {k: {"local": loc[k], "ref": ref[k]} for k in ABS_MYSQL_COL_KEYS if loc[k] != ref[k]}
    return {
        "compared": True,
        "label": label,
        "version": h.reference_info.get("mysql", {}).get("version", ""),
        "core_match": True,
        "exact_column_match": len(deltas) == 0 and local_warnings == ref_warnings,
        "local": loc,
        "ref": ref,
        "local_warnings": local_warnings,
        "ref_warnings": ref_warnings,
        "warnings_delta": warnings_delta,
        "metadata_deltas": deltas,
        "flags_delta": {
            "local_only": int(loc["flags"]) & ~int(ref["flags"]),
            "ref_only": int(ref["flags"]) & ~int(loc["flags"]),
        },
    }


def abs_compare_four_endpoints(
    h: CoexistHarness,
    *,
    label: str,
    pg_local_field: dict[str, Any] | None = None,
    pg_ref_field: dict[str, Any] | None = None,
    mysql_local_col: dict[str, Any] | None = None,
    mysql_ref_col: dict[str, Any] | None = None,
    mysql_local_warnings: int = 0,
    mysql_ref_warnings: int = 0,
    mysql_local_show_warnings: list[Any] | None = None,
    allow_tidb_plan_cache_skip_warning: bool = False,
    pg_local_value: Any = None,
    pg_ref_value: Any = None,
    mysql_local_value: Any = None,
    mysql_ref_value: Any = None,
    check_value_match: bool = True,
) -> dict[str, Any]:
    """Four-endpoint (local PG, ref PG, local MySQL, ref MySQL) ABS description & value comparator."""
    out: dict[str, Any] = {"label": label}
    if pg_local_field is not None:
        out["pg"] = abs_compare_pg_field_with_ref(h, pg_local_field, pg_ref_field, label=f"{label}.pg")
    if mysql_local_col is not None:
        out["mysql"] = abs_compare_mysql_column_with_ref(
            h,
            mysql_local_col,
            mysql_ref_col,
            label=f"{label}.mysql",
            local_warnings=mysql_local_warnings,
            ref_warnings=mysql_ref_warnings,
            local_show_warnings=mysql_local_show_warnings,
            allow_tidb_plan_cache_skip_warning=allow_tidb_plan_cache_skip_warning,
        )
    if check_value_match:
        if pg_ref_field is not None:
            h.check(
                pg_local_value == pg_ref_value,
                f"PG ABS value mismatch ({label}): local={pg_local_value!r} ref={pg_ref_value!r}",
            )
            out["pg_value_match"] = True
        if mysql_ref_col is not None:
            h.check(
                mysql_local_value == mysql_ref_value,
                f"MySQL ABS value mismatch ({label}): local={mysql_local_value!r} ref={mysql_ref_value!r}",
            )
            out["mysql_value_match"] = True
    return out


def abs_assert_pg_error_no_result(
    h: CoexistHarness,
    obs: dict[str, Any],
    expected_sqlstate: str,
    *,
    actual_tx_status: str | None = None,
    expected_tx_status: str | None = None,
    context: str = "",
) -> dict[str, Any]:
    """Assert a PG ABS error emits no RowDescription/DataRow and carries expected SQLSTATE."""
    prefix = f"[{context}] " if context else ""
    h.check(obs["status"] == PGRES_FATAL_ERROR, f"{prefix}expected PGRES_FATAL_ERROR: {obs}")
    h.check(
        obs["errors"].get("C") == expected_sqlstate,
        f"{prefix}expected PG SQLSTATE {expected_sqlstate}: {obs}",
    )
    h.check(bool(obs["errors"].get("M")), f"{prefix}expected non-empty PG error message: {obs}")
    h.check(obs["fields"] == [], f"{prefix}PG error must not carry RowDescription fields: {obs}")
    h.check(obs["rows"] == [], f"{prefix}PG error must not carry DataRow payloads: {obs}")
    if expected_tx_status is not None and actual_tx_status is not None:
        h.check(
            actual_tx_status == expected_tx_status,
            f"{prefix}PG tx_status mismatch: expected={expected_tx_status}, got={actual_tx_status}",
        )
    return {
        "sqlstate": obs["errors"].get("C", ""),
        "severity": obs["errors"].get("S", ""),
        "message": obs["errors"].get("M", ""),
        "field_count": len(obs["fields"]),
        "row_count": len(obs["rows"]),
        "tx_status": actual_tx_status or "",
    }


def abs_assert_mysql_error_no_result(
    h: CoexistHarness,
    res: dict[str, Any],
    expected_code: int,
    expected_sqlstate: str,
    *,
    context: str = "",
) -> dict[str, Any]:
    """Assert a MySQL ABS error emits no columns/rows and carries expected code/SQLSTATE."""
    prefix = f"[{context}] " if context else ""
    h.check(not res["ok"], f"{prefix}expected MySQL error: {res}")
    h.check(
        res["error_code"] == expected_code,
        f"{prefix}expected MySQL error_code={expected_code}: {res}",
    )
    h.check(
        res["sqlstate"] == expected_sqlstate,
        f"{prefix}expected MySQL sqlstate={expected_sqlstate}: {res}",
    )
    h.check(bool(res["message"]), f"{prefix}expected non-empty MySQL error message: {res}")
    h.check(res["columns"] == [], f"{prefix}MySQL error must not carry columns: {res}")
    h.check(res["rows"] == [], f"{prefix}MySQL error must not carry rows: {res}")
    return {
        "error_code": res["error_code"],
        "sqlstate": res["sqlstate"],
        "message": res["message"],
        "column_count": len(res["columns"]),
        "row_count": len(res["rows"]),
        "status_flags": res.get("status_flags", 0),
        "warnings": res.get("warnings", 0),
    }
