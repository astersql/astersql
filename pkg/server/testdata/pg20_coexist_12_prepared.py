# Copyright 2026 AsterSQL.
"""Task 12: Prepared statement, portal, and bound parameter privacy across PG and MySQL.

Verifies over real dual-entry TCP listeners (RawPgWire v3.0/v3.2, system libpq
default/3.0/3.2, and real MySQL wire COM_STMT_PREPARE/EXECUTE/CLOSE):
- PG portal lifecycle calibration against PG reference:
  * Implicit transaction negative case: Bind + Describe('P') + Sync outside BEGIN ends
    the implicit transaction (`ReadyForQuery('I')`) and destroys the named portal, so a
    subsequent Execute returns SQLSTATE `34000` (no DataRow, `I`) while the statement
    survives and the connection recovers cleanly.
  * Explicit transaction positive case (`BEGIN` on PG A and PG B): identical named
    statement `"coexist_stmt"` and identical named portal `"coexist_portal"` survive
    across `Sync` (`ReadyForQuery('T')`) with private bound parameters per connection.
- Strict interleaved order `M(33) -> A(11) -> B(22) -> M(44)`, plus 2-parameter
  `[23, 20]` (`SELECT $1::int4 AS a, $2::int8 AS b`) text, NULL, and binary execution,
  plus NULL rebinding on PG A & MySQL M and binary int4 (`55`) rebinding on PG B.
- Targeted Close / DEALLOCATE / COM_STMT_CLOSE isolation:
  * Closing PG A's portal (`Close('P')`) triggers `34000` on A only (verified both in
    explicit txn -> `E` -> `ROLLBACK` -> `I` and idle `I`), leaving A's statement, B's
    portal/statement, and MySQL M's prepared statement intact.
  * Closing PG A's statement (`Close('S')` / `DEALLOCATE`) triggers `26000` on A only
    (alongside missing-statement `26000` and missing-portal `34000`), leaving B's identical
    named objects and MySQL M's statement intact; A recovers and rebuilds `"coexist_stmt"`.
  * Closing MySQL M's statement (`COM_STMT_CLOSE`) triggers `1243`/`HY000` on closed and
    missing (`999999`) handles, leaving PG B intact; M recovers and rebuilds a statement.
- Replays full same-dialect semantics on real PG reference (`PG18_REFERENCE_DSN`) and
  real MySQL 8 reference (`MYSQL8_REFERENCE_HOST`/`PORT`), compares values, full wire
  metadata, SQLSTATE/error_code, and transaction status, and performs independent
  post-run fixture cleanup verification.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import shlex
import struct
import sys
from typing import Any
from urllib.parse import urlparse

sys.dont_write_bytecode = True

_TESTDATA_DIR = Path(__file__).resolve().parent
if str(_TESTDATA_DIR) not in sys.path:
    sys.path.insert(0, str(_TESTDATA_DIR))

from pg20_coexist_common import (  # noqa: E402
    MYSQL_BINARY_FLAG,
    MYSQL_TYPE_LONGLONG,
    MYSQL_UNSIGNED_FLAG,
    OID_INT4,
    OID_INT8,
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    PROTOCOL_VERSION_32,
    CoexistHarness,
    MysqlWireClient,
    RawPgWire,
    build_bind,
    build_close,
    build_describe,
    build_execute,
    build_parse,
    mysql_col_meta,
    parse_coexist_args,
    parse_data_row,
    parse_error_fields,
    parse_param_desc,
    parse_row_desc,
    pg_field_meta,
    redact_text,
)

TASK_ID = "pg20_12_prepared"
CAPABILITY = "DIALECT-IDENTITY-COEXIST.prepared_privacy"

STMT_NAME = "coexist_stmt"
PORTAL_NAME = "coexist_portal"
MULTI_STMT_NAME = "coexist_multi"
MULTI_PORTAL_NAME = "coexist_multi_portal"

PG_SQL_1 = "SELECT $1::int4 AS v"
PG_SQL_2 = "SELECT $1::int4 AS a, $2::int8 AS b"
MYSQL_SQL_1 = "SELECT CAST(? AS SIGNED) AS v"

PG_FIELD_KEYS = ("name", "oid", "size", "mod", "format", "table", "attribute")
MYSQL_COL_KEYS = (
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


def _norm_pg_field(field: dict[str, Any]) -> dict[str, Any]:
    return {k: field[k] for k in PG_FIELD_KEYS}


def _norm_mysql_col(col: dict[str, Any]) -> dict[str, Any]:
    out = {k: col[k] for k in MYSQL_COL_KEYS}
    out["unsigned"] = bool(col["flags"] & MYSQL_UNSIGNED_FLAG)
    out["binary"] = bool(col["flags"] & MYSQL_BINARY_FLAG)
    return out


def _assert_pg_int_field(
    h: CoexistHarness,
    field: dict[str, Any],
    *,
    expected_oid: int,
    expected_size: int,
    expected_format: int = 0,
    expected_name: str = "v",
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    h.check(field["name"] == expected_name, f"{prefix}PG field name mismatch: {field}")
    h.check(field["oid"] == expected_oid, f"{prefix}PG field oid mismatch: {field}")
    h.check(field["size"] == expected_size, f"{prefix}PG field size mismatch: {field}")
    h.check(field["mod"] == -1, f"{prefix}PG field mod mismatch: {field}")
    h.check(field["format"] == expected_format, f"{prefix}PG field format mismatch: {field}")
    h.check(field["table"] == 0, f"{prefix}PG expr table oid must be 0: {field}")
    h.check(field["attribute"] == 0, f"{prefix}PG expr attr num must be 0: {field}")
    return _norm_pg_field(field)


def _check_mysql_signed_col(
    h: CoexistHarness,
    col: dict[str, Any],
    *,
    expected_name: str = "v",
    context: str = "",
    production_failures: list[dict[str, Any]] | None = None,
) -> tuple[dict[str, Any], bool]:
    """Validate MySQL ColumnDefinition41 for `SELECT CAST(? AS SIGNED) AS v`.

    Always checks column name, catalog/table origin emptiness, signed flag, and decimals.
    For type_code / charset / binary flag, if `production_failures` is provided, records
    any real AsterSQL metadata mismatch (without weakening the final test assertion) so
    remaining independent assertions can still execute and leave complete evidence.
    """
    prefix = f"[{context}] " if context else ""
    h.check(col["catalog"] == "def", f"{prefix}MySQL catalog mismatch: {col}")
    h.check(col["schema"] == "", f"{prefix}MySQL expr schema must be empty: {col}")
    h.check(col["table"] == "", f"{prefix}MySQL expr table must be empty: {col}")
    h.check(col["org_table"] == "", f"{prefix}MySQL expr org_table must be empty: {col}")
    h.check(col["name"] == expected_name, f"{prefix}MySQL col name mismatch: {col}")
    h.check(col["org_name"] == "", f"{prefix}MySQL expr org_name must be empty: {col}")
    h.check((col["flags"] & MYSQL_UNSIGNED_FLAG) == 0, f"{prefix}MySQL must be signed: {col}")

    norm = _norm_mysql_col(col)
    type_ok = (
        col["type_code"] == MYSQL_TYPE_LONGLONG
        and col["charset"] == 63
        and (col["flags"] & MYSQL_BINARY_FLAG) != 0
        and col["decimals"] == 0
    )
    if production_failures is None:
        h.check(
            col["type_code"] == MYSQL_TYPE_LONGLONG,
            f"{prefix}MySQL type_code must be MYSQL_TYPE_LONGLONG(8): {col}",
        )
        h.check(col["charset"] == 63, f"{prefix}MySQL charset must be 63(binary): {col}")
        h.check(
            (col["flags"] & MYSQL_BINARY_FLAG) != 0,
            f"{prefix}MySQL numeric col must set BINARY flag(0x80): {col}",
        )
        h.check(col["decimals"] == 0, f"{prefix}MySQL decimals must be 0: {col}")
        return norm, True

    h.assertion_count += 1
    if not type_ok:
        production_failures.append(
            {
                "context": context,
                "sql": MYSQL_SQL_1,
                "expected": {
                    "type_code": MYSQL_TYPE_LONGLONG,
                    "charset": 63,
                    "binary": True,
                    "unsigned": False,
                    "decimals": 0,
                },
                "actual": norm,
            }
        )
    return norm, type_ok


def _wire_find(msgs: list[tuple[bytes, bytes]], tag: bytes) -> list[bytes]:
    return [body for t, body in msgs if t == tag]


def _wire_ready_status(msgs: list[tuple[bytes, bytes]]) -> str:
    if not msgs or msgs[-1][0] != b"Z" or len(msgs[-1][1]) != 1:
        raise AssertionError(f"missing ReadyForQuery terminator: {msgs!r}")
    return msgs[-1][1].decode("ascii")


def _wire_assert_error(
    h: CoexistHarness,
    msgs: list[tuple[bytes, bytes]],
    expected_sqlstate: str,
    expected_tx_status: str,
    *,
    context: str = "",
) -> dict[str, Any]:
    prefix = f"[{context}] " if context else ""
    errs = _wire_find(msgs, b"E")
    h.check(bool(errs), f"{prefix}expected ErrorResponse {expected_sqlstate}, got {msgs!r}")
    h.check(
        not _wire_find(msgs, b"D"),
        f"{prefix}must not emit DataRow on error: {msgs!r}",
    )
    h.check(
        not _wire_find(msgs, b"C"),
        f"{prefix}must not emit CommandComplete on error: {msgs!r}",
    )
    fields = parse_error_fields(errs[0])
    h.check(
        fields.get("C") == expected_sqlstate,
        f"{prefix}expected SQLSTATE {expected_sqlstate}, got {fields}",
    )
    h.check(bool(fields.get("M")), f"{prefix}expected non-empty error message: {fields}")
    tx_status = _wire_ready_status(msgs)
    h.check(
        tx_status == expected_tx_status,
        f"{prefix}expected ReadyForQuery({expected_tx_status}), got {tx_status!r}",
    )
    return {
        "sqlstate": fields.get("C", ""),
        "severity": fields.get("S", ""),
        "message": fields.get("M", ""),
        "tx_status": tx_status,
        "data_rows": 0,
    }


def _wire_simple_ok(
    h: CoexistHarness,
    wire: RawPgWire,
    sql: str,
    expected_tx_status: str,
    *,
    context: str = "",
) -> list[tuple[bytes, bytes]]:
    wire.send_msg(b"Q", sql.encode("utf-8") + b"\x00")
    msgs = wire.read_until_ready()
    prefix = f"[{context}] " if context else ""
    h.check(not _wire_find(msgs, b"E"), f"{prefix}unexpected error for {sql!r}: {msgs!r}")
    tx = _wire_ready_status(msgs)
    h.check(
        tx == expected_tx_status,
        f"{prefix}expected tx_status={expected_tx_status} after {sql!r}, got {tx!r}",
    )
    return msgs


def _parse_pg_dsn_for_wire(dsn: str) -> dict[str, Any] | None:
    """Extract host/port/user/dbname from PG18_REFERENCE_DSN for trust-auth RawPgWire.

    Returns None if password is set or host/port cannot be determined. Never logs DSN.
    """
    raw = dsn.strip()
    if not raw:
        return None
    if raw.startswith("postgres://") or raw.startswith("postgresql://"):
        parsed = urlparse(raw)
        if parsed.password:
            return None
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or 5432
        user = parsed.username or "postgres"
        dbname = (parsed.path or "/postgres").lstrip("/") or "postgres"
        return {"host": host, "port": port, "user": user, "dbname": dbname}
    try:
        tokens = shlex.split(raw)
    except ValueError:
        return None
    kv: dict[str, str] = {}
    for tok in tokens:
        if "=" in tok:
            k, v = tok.split("=", 1)
            kv[k.strip()] = v.strip()
    if kv.get("password"):
        return None
    host = kv.get("host") or kv.get("hostaddr")
    port_s = kv.get("port")
    if not host or not port_s:
        return None
    try:
        port = int(port_s)
    except ValueError:
        return None
    return {
        "host": host,
        "port": port,
        "user": kv.get("user", "postgres"),
        "dbname": kv.get("dbname", "postgres"),
    }


def _open_pg_ref_wire(params: dict[str, Any], version: int) -> RawPgWire | None:
    wire = RawPgWire(params["host"], params["port"], timeout=10.0)
    try:
        wire.send_startup(
            version,
            [("user", params["user"]), ("database", params["dbname"])],
        )
        msgs = wire.read_until_ready()
        if not msgs or msgs[-1] != (b"Z", b"I"):
            wire.close()
            return None
        return wire
    except Exception:
        wire.close()
        return None


def _run_pg_wire_protocol_sequence(
    h: CoexistHarness,
    wire_a: RawPgWire,
    wire_b: RawPgWire,
    *,
    label: str,
    mysql_m: MysqlWireClient | None = None,
    mysql_stmt_id: int | None = None,
    production_failures: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Run the full PG RawPgWire (A & B) + optional MySQL M interleaved sequence.

    Shared identically between local AsterSQL execution and PG reference replay so
    every value, 7-key RowDescription, ParameterDescription, SQLSTATE, and tx_status
    can be compared 1-to-1.
    """
    seq: dict[str, Any] = {"label": label}

    # 1) Parse + Describe('S') identical named statement on PG A & PG B
    desc_s: dict[str, Any] = {}
    for wire, tag in ((wire_a, "A"), (wire_b, "B")):
        wire.send_msg(b"P", build_parse(STMT_NAME, PG_SQL_1, [OID_INT4]))
        wire.send_msg(b"D", build_describe("S", STMT_NAME))
        wire.send_msg(b"S", b"")
        msgs = wire.read_until_ready()
        h.check(not _wire_find(msgs, b"E"), f"{label}.{tag} parse/desc error: {msgs!r}")
        h.check(bool(_wire_find(msgs, b"1")), f"{label}.{tag} missing ParseComplete")
        pdesc = parse_param_desc(_wire_find(msgs, b"t")[0])
        h.check(pdesc == [OID_INT4], f"{label}.{tag} param desc mismatch: {pdesc}")
        rdesc = parse_row_desc(_wire_find(msgs, b"T")[0])
        h.check(len(rdesc) == 1, f"{label}.{tag} expected 1 col: {rdesc}")
        f0 = _assert_pg_int_field(
            h,
            rdesc[0],
            expected_oid=OID_INT4,
            expected_size=4,
            expected_format=0,
            expected_name="v",
            context=f"{label}.{tag}.describe_s",
        )
        h.check(_wire_ready_status(msgs) == "I", f"{label}.{tag} expected I")
        desc_s[tag] = {"param_oids": pdesc, "fields": [f0], "tx_status": "I"}
    seq["describe_s_single"] = desc_s

    # 2) Parse + Describe('S') 2-parameter statement [23, 20] on PG A
    wire_a.send_msg(b"P", build_parse(MULTI_STMT_NAME, PG_SQL_2, [OID_INT4, OID_INT8]))
    wire_a.send_msg(b"D", build_describe("S", MULTI_STMT_NAME))
    wire_a.send_msg(b"S", b"")
    multi_msgs = wire_a.read_until_ready()
    h.check(not _wire_find(multi_msgs, b"E"), f"{label}.A multi parse error: {multi_msgs!r}")
    multi_pdesc = parse_param_desc(_wire_find(multi_msgs, b"t")[0])
    h.check(multi_pdesc == [OID_INT4, OID_INT8], f"{label}.A multi param OIDs: {multi_pdesc}")
    multi_rdesc = parse_row_desc(_wire_find(multi_msgs, b"T")[0])
    h.check(len(multi_rdesc) == 2, f"{label}.A multi row desc len: {multi_rdesc}")
    mf0 = _assert_pg_int_field(
        h,
        multi_rdesc[0],
        expected_oid=OID_INT4,
        expected_size=4,
        expected_format=0,
        expected_name="a",
        context=f"{label}.A.multi_desc.a",
    )
    mf1 = _assert_pg_int_field(
        h,
        multi_rdesc[1],
        expected_oid=OID_INT8,
        expected_size=8,
        expected_format=0,
        expected_name="b",
        context=f"{label}.A.multi_desc.b",
    )
    h.check(_wire_ready_status(multi_msgs) == "I", f"{label}.A multi expected I")
    seq["describe_s_multi"] = {"param_oids": multi_pdesc, "fields": [mf0, mf1], "tx_status": "I"}

    # 3) Negative lifecycle case: outside BEGIN, Bind + Describe('P') + Sync ends implicit
    # transaction and destroys named portal -> subsequent Execute returns 34000 (I) while
    # the statement survives and connection recovers cleanly.
    wire_a.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [0], ["11"], [0]))
    wire_a.send_msg(b"D", build_describe("P", PORTAL_NAME))
    wire_a.send_msg(b"S", b"")
    imp_bind_msgs = wire_a.read_until_ready()
    h.check(
        not _wire_find(imp_bind_msgs, b"E") and bool(_wire_find(imp_bind_msgs, b"2")),
        f"{label}.A implicit bind failed: {imp_bind_msgs!r}",
    )
    imp_bind_field = _assert_pg_int_field(
        h,
        parse_row_desc(_wire_find(imp_bind_msgs, b"T")[0])[0],
        expected_oid=OID_INT4,
        expected_size=4,
        expected_format=0,
        expected_name="v",
        context=f"{label}.A.implicit_bind_desc",
    )
    h.check(_wire_ready_status(imp_bind_msgs) == "I", f"{label}.A implicit bind expected I")

    wire_a.send_msg(b"E", build_execute(PORTAL_NAME, 0))
    wire_a.send_msg(b"S", b"")
    imp_exec_err = _wire_assert_error(
        h,
        wire_a.read_until_ready(),
        "34000",
        "I",
        context=f"{label}.A.implicit_portal_expired_after_sync",
    )
    # Statement survived implicit portal destruction; recovery query succeeds immediately.
    rec_imp = _wire_simple_ok(h, wire_a, "SELECT 5::int4 AS v", "I", context=f"{label}.A.imp_rec")
    h.check(
        [parse_data_row(b) for b in _wire_find(rec_imp, b"D")] == [[b"5"]],
        f"{label}.A implicit recovery row mismatch",
    )
    seq["implicit_portal_expiry"] = {
        "bind_describe_field": imp_bind_field,
        "post_sync_execute_error": imp_exec_err,
        "recovery_row": ["5"],
    }

    # 4) Explicit transaction positive case: BEGIN on A and B so named portals survive Sync
    _wire_simple_ok(h, wire_a, "BEGIN", "T", context=f"{label}.A.begin")
    _wire_simple_ok(h, wire_b, "BEGIN", "T", context=f"{label}.B.begin")

    wire_a.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [0], ["11"], [0]))
    wire_a.send_msg(b"D", build_describe("P", PORTAL_NAME))
    wire_a.send_msg(b"S", b"")
    ba_msgs = wire_a.read_until_ready()
    h.check(
        not _wire_find(ba_msgs, b"E") and bool(_wire_find(ba_msgs, b"2")),
        f"{label}.A explicit bind failed: {ba_msgs!r}",
    )
    ba_field = _assert_pg_int_field(
        h,
        parse_row_desc(_wire_find(ba_msgs, b"T")[0])[0],
        expected_oid=OID_INT4,
        expected_size=4,
        expected_format=0,
        expected_name="v",
        context=f"{label}.A.explicit_bind_desc",
    )
    h.check(_wire_ready_status(ba_msgs) == "T", f"{label}.A explicit bind expected T")

    wire_b.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [0], ["22"], [0]))
    wire_b.send_msg(b"D", build_describe("P", PORTAL_NAME))
    wire_b.send_msg(b"S", b"")
    bb_msgs = wire_b.read_until_ready()
    h.check(
        not _wire_find(bb_msgs, b"E") and bool(_wire_find(bb_msgs, b"2")),
        f"{label}.B explicit bind failed: {bb_msgs!r}",
    )
    bb_field = _assert_pg_int_field(
        h,
        parse_row_desc(_wire_find(bb_msgs, b"T")[0])[0],
        expected_oid=OID_INT4,
        expected_size=4,
        expected_format=0,
        expected_name="v",
        context=f"{label}.B.explicit_bind_desc",
    )
    h.check(_wire_ready_status(bb_msgs) == "T", f"{label}.B explicit bind expected T")

    # 5) Strict interleaved order: M(33) -> A(11) -> B(22) -> M(44)
    interleaved: dict[str, Any] = {"order": []}
    if mysql_m is not None and mysql_stmt_id is not None:
        res_m1 = mysql_m.stmt_execute(mysql_stmt_id, [(MYSQL_TYPE_LONGLONG, 33)])
        h.check(
            bool(res_m1["ok"]) and res_m1["rows"] == [["33"]],
            f"{label}.M(33) failed: {res_m1}",
        )
        m1_col, m1_type_ok = _check_mysql_signed_col(
            h,
            res_m1["columns"][0],
            expected_name="v",
            context=f"{label}.M(33)",
            production_failures=production_failures,
        )
        interleaved["order"].append("M:33")
        interleaved["M_33"] = {
            "rows": res_m1["rows"],
            "column": m1_col,
            "type_ok": m1_type_ok,
            "warnings": res_m1["warnings"],
            "status_flags": res_m1["status_flags"],
        }

    wire_a.send_msg(b"E", build_execute(PORTAL_NAME, 0))
    wire_a.send_msg(b"S", b"")
    ea_msgs = wire_a.read_until_ready()
    h.check(not _wire_find(ea_msgs, b"E"), f"{label}.A(11) error: {ea_msgs!r}")
    h.check(
        [parse_data_row(b) for b in _wire_find(ea_msgs, b"D")] == [[b"11"]],
        f"{label}.A(11) row mismatch: {ea_msgs!r}",
    )
    h.check(_wire_ready_status(ea_msgs) == "T", f"{label}.A(11) expected T")
    interleaved["order"].append("A:11")
    interleaved["A_11"] = {"rows_text": [["11"]], "tx_status": "T", "bind_field": ba_field}

    wire_b.send_msg(b"E", build_execute(PORTAL_NAME, 0))
    wire_b.send_msg(b"S", b"")
    eb_msgs = wire_b.read_until_ready()
    h.check(not _wire_find(eb_msgs, b"E"), f"{label}.B(22) error: {eb_msgs!r}")
    h.check(
        [parse_data_row(b) for b in _wire_find(eb_msgs, b"D")] == [[b"22"]],
        f"{label}.B(22) row mismatch: {eb_msgs!r}",
    )
    h.check(_wire_ready_status(eb_msgs) == "T", f"{label}.B(22) expected T")
    interleaved["order"].append("B:22")
    interleaved["B_22"] = {"rows_text": [["22"]], "tx_status": "T", "bind_field": bb_field}

    if mysql_m is not None and mysql_stmt_id is not None:
        res_m2 = mysql_m.stmt_execute(mysql_stmt_id, [(MYSQL_TYPE_LONGLONG, 44)])
        h.check(
            bool(res_m2["ok"]) and res_m2["rows"] == [["44"]],
            f"{label}.M(44) failed: {res_m2}",
        )
        m2_col, m2_type_ok = _check_mysql_signed_col(
            h,
            res_m2["columns"][0],
            expected_name="v",
            context=f"{label}.M(44)",
            production_failures=production_failures,
        )
        interleaved["order"].append("M:44")
        interleaved["M_44"] = {
            "rows": res_m2["rows"],
            "column": m2_col,
            "type_ok": m2_type_ok,
            "warnings": res_m2["warnings"],
            "status_flags": res_m2["status_flags"],
        }
    seq["interleaved"] = interleaved

    # 6) 2-parameter [23, 20] execution on PG A (text, NULL + negative int8, binary)
    multi_exec: dict[str, Any] = {}
    wire_a.send_msg(
        b"B",
        build_bind(MULTI_PORTAL_NAME, MULTI_STMT_NAME, [0, 0], ["12", "90000000002"], [0, 0]),
    )
    wire_a.send_msg(b"D", build_describe("P", MULTI_PORTAL_NAME))
    wire_a.send_msg(b"E", build_execute(MULTI_PORTAL_NAME, 0))
    wire_a.send_msg(b"C", build_close("P", MULTI_PORTAL_NAME))
    wire_a.send_msg(b"S", b"")
    m_txt = wire_a.read_until_ready()
    h.check(not _wire_find(m_txt, b"E"), f"{label}.A multi text error: {m_txt!r}")
    m_txt_rdesc = parse_row_desc(_wire_find(m_txt, b"T")[0])
    mtf0 = _assert_pg_int_field(
        h, m_txt_rdesc[0], expected_oid=OID_INT4, expected_size=4, expected_format=0, expected_name="a", context=f"{label}.multi.txt.a"
    )
    mtf1 = _assert_pg_int_field(
        h, m_txt_rdesc[1], expected_oid=OID_INT8, expected_size=8, expected_format=0, expected_name="b", context=f"{label}.multi.txt.b"
    )
    h.check(
        [parse_data_row(b) for b in _wire_find(m_txt, b"D")] == [[b"12", b"90000000002"]],
        f"{label}.A multi text row mismatch",
    )
    h.check(_wire_ready_status(m_txt) == "T", f"{label}.A multi text expected T")
    multi_exec["text"] = {"rows_text": [["12", "90000000002"]], "fields": [mtf0, mtf1]}

    wire_a.send_msg(
        b"B",
        build_bind(MULTI_PORTAL_NAME, MULTI_STMT_NAME, [0, 0], [None, "-90000000002"], [0, 0]),
    )
    wire_a.send_msg(b"E", build_execute(MULTI_PORTAL_NAME, 0))
    wire_a.send_msg(b"C", build_close("P", MULTI_PORTAL_NAME))
    wire_a.send_msg(b"S", b"")
    m_null = wire_a.read_until_ready()
    h.check(not _wire_find(m_null, b"E"), f"{label}.A multi null error: {m_null!r}")
    h.check(
        [parse_data_row(b) for b in _wire_find(m_null, b"D")] == [[None, b"-90000000002"]],
        f"{label}.A multi null row mismatch",
    )
    multi_exec["null_mixed"] = {"rows_text": [[None, "-90000000002"]]}

    bin_a = struct.pack("!i", -23)
    bin_b = struct.pack("!q", 90000000003)
    wire_a.send_msg(
        b"B",
        build_bind(MULTI_PORTAL_NAME, MULTI_STMT_NAME, [1, 1], [bin_a, bin_b], [1, 1]),
    )
    wire_a.send_msg(b"D", build_describe("P", MULTI_PORTAL_NAME))
    wire_a.send_msg(b"E", build_execute(MULTI_PORTAL_NAME, 0))
    wire_a.send_msg(b"C", build_close("P", MULTI_PORTAL_NAME))
    wire_a.send_msg(b"S", b"")
    m_bin = wire_a.read_until_ready()
    h.check(not _wire_find(m_bin, b"E"), f"{label}.A multi bin error: {m_bin!r}")
    m_bin_rdesc = parse_row_desc(_wire_find(m_bin, b"T")[0])
    mbf0 = _assert_pg_int_field(
        h, m_bin_rdesc[0], expected_oid=OID_INT4, expected_size=4, expected_format=1, expected_name="a", context=f"{label}.multi.bin.a"
    )
    mbf1 = _assert_pg_int_field(
        h, m_bin_rdesc[1], expected_oid=OID_INT8, expected_size=8, expected_format=1, expected_name="b", context=f"{label}.multi.bin.b"
    )
    h.check(
        [parse_data_row(b) for b in _wire_find(m_bin, b"D")] == [[bin_a, bin_b]],
        f"{label}.A multi bin row mismatch",
    )
    multi_exec["binary"] = {
        "rows_hex": [[bin_a.hex(), bin_b.hex()]],
        "fields": [mbf0, mbf1],
    }
    seq["multi_param_exec"] = multi_exec

    # 7) Rebind NULL on PG A & MySQL M, and binary int4(55) on PG B (inside open txns)
    wire_a.send_msg(b"C", build_close("P", PORTAL_NAME))
    wire_a.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [0], [None], [0]))
    wire_a.send_msg(b"D", build_describe("P", PORTAL_NAME))
    wire_a.send_msg(b"E", build_execute(PORTAL_NAME, 0))
    wire_a.send_msg(b"S", b"")
    null_a = wire_a.read_until_ready()
    h.check(not _wire_find(null_a, b"E"), f"{label}.A NULL rebind error: {null_a!r}")
    null_a_field = _assert_pg_int_field(
        h,
        parse_row_desc(_wire_find(null_a, b"T")[0])[0],
        expected_oid=OID_INT4,
        expected_size=4,
        expected_format=0,
        expected_name="v",
        context=f"{label}.A.null_rebind",
    )
    h.check(
        [parse_data_row(b) for b in _wire_find(null_a, b"D")] == [[None]],
        f"{label}.A NULL row mismatch",
    )
    h.check(_wire_ready_status(null_a) == "T", f"{label}.A NULL expected T")

    bin_55 = struct.pack("!i", 55)
    wire_b.send_msg(b"C", build_close("P", PORTAL_NAME))
    wire_b.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [1], [bin_55], [1]))
    wire_b.send_msg(b"D", build_describe("P", PORTAL_NAME))
    wire_b.send_msg(b"E", build_execute(PORTAL_NAME, 0))
    wire_b.send_msg(b"S", b"")
    bin_b = wire_b.read_until_ready()
    h.check(not _wire_find(bin_b, b"E"), f"{label}.B bin55 error: {bin_b!r}")
    bin_b_field = _assert_pg_int_field(
        h,
        parse_row_desc(_wire_find(bin_b, b"T")[0])[0],
        expected_oid=OID_INT4,
        expected_size=4,
        expected_format=1,
        expected_name="v",
        context=f"{label}.B.bin55_rebind",
    )
    h.check(
        [parse_data_row(b) for b in _wire_find(bin_b, b"D")] == [[bin_55]],
        f"{label}.B bin55 row mismatch",
    )
    h.check(_wire_ready_status(bin_b) == "T", f"{label}.B bin55 expected T")

    rebind_info: dict[str, Any] = {
        "pg_a_null": {"rows": [[None]], "field": null_a_field, "tx_status": "T"},
        "pg_b_bin55": {"rows_hex": [[bin_55.hex()]], "field": bin_b_field, "tx_status": "T"},
    }
    if mysql_m is not None and mysql_stmt_id is not None:
        res_m_null = mysql_m.stmt_execute(mysql_stmt_id, [(MYSQL_TYPE_LONGLONG, None)])
        h.check(
            bool(res_m_null["ok"]) and res_m_null["rows"] == [[None]],
            f"{label}.M(NULL) failed: {res_m_null}",
        )
        mn_col, mn_type_ok = _check_mysql_signed_col(
            h,
            res_m_null["columns"][0],
            expected_name="v",
            context=f"{label}.M(NULL)",
            production_failures=production_failures,
        )
        rebind_info["mysql_null"] = {
            "rows": res_m_null["rows"],
            "column": mn_col,
            "type_ok": mn_type_ok,
        }
    seq["rebind"] = rebind_info

    # 8) Targeted Close('P') on PG A -> 34000 inside BEGIN (tx_status E -> ROLLBACK -> I)
    # and idle Execute -> 34000 (I), while A's statement, B's portal/stmt, and M stay alive
    wire_a.send_msg(b"C", build_close("P", PORTAL_NAME))
    wire_a.send_msg(b"S", b"")
    close_pa = wire_a.read_until_ready()
    h.check(
        bool(_wire_find(close_pa, b"3")) and not _wire_find(close_pa, b"E"),
        f"{label}.A Close(P) failed: {close_pa!r}",
    )
    h.check(_wire_ready_status(close_pa) == "T", f"{label}.A Close(P) expected T")

    wire_a.send_msg(b"D", build_describe("P", PORTAL_NAME))
    wire_a.send_msg(b"S", b"")
    closed_portal_desc = _wire_assert_error(
        h,
        wire_a.read_until_ready(),
        "34000",
        "E",
        context=f"{label}.A.closed_portal_describe_in_tx",
    )
    _wire_simple_ok(h, wire_a, "ROLLBACK", "I", context=f"{label}.A.rollback_after_34000")

    wire_a.send_msg(b"E", build_execute(PORTAL_NAME, 0))
    wire_a.send_msg(b"S", b"")
    closed_portal_exec = _wire_assert_error(
        h,
        wire_a.read_until_ready(),
        "34000",
        "I",
        context=f"{label}.A.closed_portal_execute_idle",
    )

    # PG A's statement survived Close('P') and ROLLBACK: rebind & execute 66 inside BEGIN
    _wire_simple_ok(h, wire_a, "BEGIN", "T", context=f"{label}.A.rebind_after_close_p_begin")
    wire_a.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [0], ["66"], [0]))
    wire_a.send_msg(b"E", build_execute(PORTAL_NAME, 0))
    wire_a.send_msg(b"S", b"")
    rebound_a = wire_a.read_until_ready()
    h.check(not _wire_find(rebound_a, b"E"), f"{label}.A rebound 66 error: {rebound_a!r}")
    h.check(
        [parse_data_row(b) for b in _wire_find(rebound_a, b"D")] == [[b"66"]],
        f"{label}.A rebound 66 row mismatch",
    )
    _wire_simple_ok(h, wire_a, "COMMIT", "I", context=f"{label}.A.rebind_after_close_p_commit")

    # PG B's portal (still inside B's open BEGIN!) and MySQL M remain unaffected
    wire_b.send_msg(b"D", build_describe("P", PORTAL_NAME))
    wire_b.send_msg(b"S", b"")
    still_b = wire_b.read_until_ready()
    h.check(not _wire_find(still_b, b"E"), f"{label}.B portal affected by A Close(P): {still_b!r}")
    still_b_field = _assert_pg_int_field(
        h,
        parse_row_desc(_wire_find(still_b, b"T")[0])[0],
        expected_oid=OID_INT4,
        expected_size=4,
        expected_format=1,
        expected_name="v",
        context=f"{label}.B.portal_still_alive_after_a_close_p",
    )
    h.check(_wire_ready_status(still_b) == "T", f"{label}.B portal still alive expected T")

    # 9) Targeted Close('S') on PG A -> 26000; missing stmt 26000 & missing portal 34000;
    # A recovers & rebuilds STMT_NAME; PG B and MySQL M remain unaffected
    wire_a.send_msg(b"C", build_close("S", STMT_NAME))
    wire_a.send_msg(b"C", build_close("S", MULTI_STMT_NAME))
    wire_a.send_msg(b"S", b"")
    close_sa = wire_a.read_until_ready()
    h.check(
        len(_wire_find(close_sa, b"3")) == 2 and not _wire_find(close_sa, b"E"),
        f"{label}.A Close(S) failed: {close_sa!r}",
    )
    h.check(_wire_ready_status(close_sa) == "I", f"{label}.A Close(S) expected I")

    wire_a.send_msg(b"D", build_describe("S", STMT_NAME))
    wire_a.send_msg(b"S", b"")
    closed_stmt_desc = _wire_assert_error(
        h, wire_a.read_until_ready(), "26000", "I", context=f"{label}.A.closed_stmt_desc"
    )

    wire_a.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [0], ["1"], [0]))
    wire_a.send_msg(b"S", b"")
    closed_stmt_bind = _wire_assert_error(
        h, wire_a.read_until_ready(), "26000", "I", context=f"{label}.A.closed_stmt_bind"
    )

    wire_a.send_msg(b"D", build_describe("S", "missing_stmt_pg20"))
    wire_a.send_msg(b"S", b"")
    missing_stmt_err = _wire_assert_error(
        h, wire_a.read_until_ready(), "26000", "I", context=f"{label}.A.missing_stmt"
    )

    wire_a.send_msg(b"D", build_describe("P", "missing_portal_pg20"))
    wire_a.send_msg(b"S", b"")
    missing_portal_err = _wire_assert_error(
        h, wire_a.read_until_ready(), "34000", "I", context=f"{label}.A.missing_portal"
    )

    # PG A recovers cleanly AND rebuilds STMT_NAME with value 70, then closes cleanly
    rec_a = _wire_simple_ok(h, wire_a, "SELECT 7::int4 AS v", "I", context=f"{label}.A.rec_after_26000")
    h.check(
        [parse_data_row(b) for b in _wire_find(rec_a, b"D")] == [[b"7"]],
        f"{label}.A recovery row mismatch",
    )
    wire_a.send_msg(b"P", build_parse(STMT_NAME, PG_SQL_1, [OID_INT4]))
    wire_a.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [0], ["70"], [0]))
    wire_a.send_msg(b"E", build_execute(PORTAL_NAME, 0))
    wire_a.send_msg(b"C", build_close("S", STMT_NAME))
    wire_a.send_msg(b"S", b"")
    rebuilt_a = wire_a.read_until_ready()
    h.check(not _wire_find(rebuilt_a, b"E"), f"{label}.A rebuild failed: {rebuilt_a!r}")
    h.check(
        [parse_data_row(b) for b in _wire_find(rebuilt_a, b"D")] == [[b"70"]],
        f"{label}.A rebuild row mismatch",
    )

    # PG B still executes identical named statement & portal after PG A closed/rebuilt its copy
    wire_b.send_msg(b"C", build_close("P", PORTAL_NAME))
    wire_b.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [0], ["88"], [0]))
    wire_b.send_msg(b"E", build_execute(PORTAL_NAME, 0))
    wire_b.send_msg(b"S", b"")
    still_b_exec = wire_b.read_until_ready()
    h.check(not _wire_find(still_b_exec, b"E"), f"{label}.B exec after A Close(S): {still_b_exec!r}")
    h.check(
        [parse_data_row(b) for b in _wire_find(still_b_exec, b"D")] == [[b"88"]],
        f"{label}.B exec after A Close(S) row mismatch",
    )

    seq["close_and_error_isolation"] = {
        "pg_a_closed_portal_describe_in_tx": closed_portal_desc,
        "pg_a_closed_portal_execute_idle": closed_portal_exec,
        "pg_a_rebound_after_close_p": ["66"],
        "pg_b_portal_still_alive_field": still_b_field,
        "pg_a_closed_stmt_describe": closed_stmt_desc,
        "pg_a_closed_stmt_bind": closed_stmt_bind,
        "pg_a_missing_stmt": missing_stmt_err,
        "pg_a_missing_portal": missing_portal_err,
        "pg_a_recovery_and_rebuild": {"simple": ["7"], "rebuilt": ["70"]},
        "pg_b_after_a_close_s": ["88"],
    }
    return seq


def _run_raw_wire_isolation(
    h: CoexistHarness,
    mysql_m: MysqlWireClient,
    version: int,
    ver_label: str,
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    production_failures: list[dict[str, Any]],
) -> tuple[dict[str, Any], bool]:
    """Run RawPgWire v3.0/v3.2 + MySQL COM_STMT_* isolation and compare with references."""
    case_id = f"t12_raw_wire_prepared_portal_isolation_{ver_label}"
    before_failures = len(production_failures)
    wire_a = h.open_pg_wire(dbname=h.db_d, version=version)
    wire_b = h.open_pg_wire(dbname=h.db_d, version=version)
    stmt_m_id: int | None = None
    try:
        # MySQL M prepares its statement
        prep_m = mysql_m.stmt_prepare(MYSQL_SQL_1)
        h.check(bool(prep_m["ok"]), f"{case_id}: MySQL prepare failed: {prep_m}")
        h.check(
            prep_m["num_params"] == 1 and prep_m["num_columns"] == 1 and prep_m["stmt_id"] > 0,
            f"{case_id}: unexpected MySQL prepare counts: {prep_m}",
        )
        stmt_m_id = prep_m["stmt_id"]
        prep_m_col, prep_m_type_ok = _check_mysql_signed_col(
            h,
            prep_m["column_defs"][0],
            expected_name="v",
            context=f"{case_id}.M.prepare_desc",
            production_failures=production_failures,
        )

        # Shared PG wire + interleaved M(33) -> A(11) -> B(22) -> M(44) + Close(P)/Close(S)
        seq = _run_pg_wire_protocol_sequence(
            h,
            wire_a,
            wire_b,
            label=case_id,
            mysql_m=mysql_m,
            mysql_stmt_id=stmt_m_id,
            production_failures=production_failures,
        )

        # MySQL M still executes stmt_m_id after PG A closed/rebuilt its statement
        res_m_after = mysql_m.stmt_execute(stmt_m_id, [(MYSQL_TYPE_LONGLONG, 99)])
        h.check(
            bool(res_m_after["ok"]) and res_m_after["rows"] == [["99"]],
            f"{case_id}: MySQL M(99) after PG A close failed: {res_m_after}",
        )
        m_after_col, _ = _check_mysql_signed_col(
            h,
            res_m_after["columns"][0],
            expected_name="v",
            context=f"{case_id}.M(99)",
            production_failures=production_failures,
        )

        # Close MySQL M's statement -> closed & missing return 1243/HY000, no pseudo-success
        closed_m_id = stmt_m_id
        mysql_m.stmt_close(closed_m_id)
        stmt_m_id = None

        err_m_closed = mysql_m.stmt_execute(closed_m_id, [(MYSQL_TYPE_LONGLONG, 1)])
        h.check(not err_m_closed["ok"], f"{case_id}: expected closed MySQL stmt error")
        h.check(
            err_m_closed["error_code"] == 1243 and err_m_closed["sqlstate"] == "HY000",
            f"{case_id}: expected 1243/HY000 on closed stmt: {err_m_closed}",
        )
        h.check(
            err_m_closed["columns"] == [] and err_m_closed["rows"] == [],
            f"{case_id}: closed MySQL error must carry no columns/rows: {err_m_closed}",
        )

        err_m_missing = mysql_m.stmt_execute(999999, [(MYSQL_TYPE_LONGLONG, 1)])
        h.check(not err_m_missing["ok"], f"{case_id}: expected missing MySQL stmt error")
        h.check(
            err_m_missing["error_code"] == 1243 and err_m_missing["sqlstate"] == "HY000",
            f"{case_id}: expected 1243/HY000 on missing stmt: {err_m_missing}",
        )
        h.check(
            err_m_missing["columns"] == [] and err_m_missing["rows"] == [],
            f"{case_id}: missing MySQL error must carry no columns/rows: {err_m_missing}",
        )

        # PG B still executes cleanly after MySQL M closed stmt; then COMMIT & clean Close
        wire_b.send_msg(b"C", build_close("P", PORTAL_NAME))
        wire_b.send_msg(b"B", build_bind(PORTAL_NAME, STMT_NAME, [0], ["101"], [0]))
        wire_b.send_msg(b"E", build_execute(PORTAL_NAME, 0))
        wire_b.send_msg(b"S", b"")
        still_b_final = wire_b.read_until_ready()
        h.check(not _wire_find(still_b_final, b"E"), f"{case_id}: PG B final exec failed")
        h.check(
            [parse_data_row(b) for b in _wire_find(still_b_final, b"D")] == [[b"101"]],
            f"{case_id}: PG B final row mismatch",
        )
        _wire_simple_ok(h, wire_b, "COMMIT", "I", context=f"{case_id}.B.final_commit")
        wire_b.send_msg(b"C", build_close("S", STMT_NAME))
        wire_b.send_msg(b"S", b"")
        close_b = wire_b.read_until_ready()
        h.check(
            bool(_wire_find(close_b, b"3")) and not _wire_find(close_b, b"E"),
            f"{case_id}: PG B final Close(S) failed: {close_b!r}",
        )

        # MySQL M recovers by preparing and executing a fresh statement, then closes cleanly
        rec_prep = mysql_m.stmt_prepare(MYSQL_SQL_1)
        h.check(bool(rec_prep["ok"]), f"{case_id}: MySQL recovery prepare failed: {rec_prep}")
        stmt_m_id = rec_prep["stmt_id"]
        rec_exec = mysql_m.stmt_execute(stmt_m_id, [(MYSQL_TYPE_LONGLONG, 102)])
        h.check(
            bool(rec_exec["ok"]) and rec_exec["rows"] == [["102"]],
            f"{case_id}: MySQL recovery exec 102 failed: {rec_exec}",
        )
        m_rec_col, _ = _check_mysql_signed_col(
            h,
            rec_exec["columns"][0],
            expected_name="v",
            context=f"{case_id}.M.recovery(102)",
            production_failures=production_failures,
        )
        mysql_m.stmt_close(stmt_m_id)
        stmt_m_id = None

        # Differential comparison with PG reference (wire trace) and MySQL reference
        pg_diff: dict[str, Any] = {"compared": False}
        if pg_ref is not None and ver_label in pg_ref.get("wire", {}):
            ref_seq = pg_ref["wire"][ver_label]
            h.check(
                seq["describe_s_single"] == ref_seq["describe_s_single"],
                f"{case_id}: PG describe_s_single diff: local={seq['describe_s_single']} ref={ref_seq['describe_s_single']}",
            )
            h.check(
                seq["describe_s_multi"] == ref_seq["describe_s_multi"],
                f"{case_id}: PG describe_s_multi diff: local={seq['describe_s_multi']} ref={ref_seq['describe_s_multi']}",
            )
            h.check(
                seq["implicit_portal_expiry"]["post_sync_execute_error"]["sqlstate"]
                == ref_seq["implicit_portal_expiry"]["post_sync_execute_error"]["sqlstate"]
                and seq["implicit_portal_expiry"]["post_sync_execute_error"]["tx_status"]
                == ref_seq["implicit_portal_expiry"]["post_sync_execute_error"]["tx_status"],
                f"{case_id}: PG implicit portal expiry diff",
            )
            h.check(
                seq["multi_param_exec"] == ref_seq["multi_param_exec"],
                f"{case_id}: PG multi_param_exec diff",
            )
            h.check(
                seq["rebind"]["pg_a_null"] == ref_seq["rebind"]["pg_a_null"]
                and seq["rebind"]["pg_b_bin55"] == ref_seq["rebind"]["pg_b_bin55"],
                f"{case_id}: PG rebind diff",
            )
            loc_ce = seq["close_and_error_isolation"]
            ref_ce = ref_seq["close_and_error_isolation"]
            for err_key in (
                "pg_a_closed_portal_describe_in_tx",
                "pg_a_closed_portal_execute_idle",
                "pg_a_closed_stmt_describe",
                "pg_a_closed_stmt_bind",
                "pg_a_missing_stmt",
                "pg_a_missing_portal",
            ):
                h.check(
                    loc_ce[err_key]["sqlstate"] == ref_ce[err_key]["sqlstate"]
                    and loc_ce[err_key]["tx_status"] == ref_ce[err_key]["tx_status"],
                    f"{case_id}: PG error diff on {err_key}: local={loc_ce[err_key]} ref={ref_ce[err_key]}",
                )
            h.check(
                loc_ce["pg_b_portal_still_alive_field"] == ref_ce["pg_b_portal_still_alive_field"],
                f"{case_id}: PG B portal field diff",
            )
            pg_diff = {
                "compared": True,
                "server_version_num": pg_ref["server_version_num"],
                "exact_target_180006": pg_ref["exact_target_180006"],
                "wire_match": True,
            }

        my_diff: dict[str, Any] = {"compared": False}
        if my_ref is not None:
            h.check(
                err_m_closed["error_code"] == my_ref["closed_err"]["error_code"]
                and err_m_closed["sqlstate"] == my_ref["closed_err"]["sqlstate"],
                f"{case_id}: MySQL closed err diff",
            )
            h.check(
                err_m_missing["error_code"] == my_ref["missing_err"]["error_code"]
                and err_m_missing["sqlstate"] == my_ref["missing_err"]["sqlstate"],
                f"{case_id}: MySQL missing err diff",
            )
            my_exec_deltas = {
                k: {"local": seq["interleaved"]["M_33"]["column"][k], "ref": my_ref["exec_33"]["column"][k]}
                for k in MYSQL_COL_KEYS
                if seq["interleaved"]["M_33"]["column"][k] != my_ref["exec_33"]["column"][k]
            }
            my_prep_deltas = {
                k: {"local": prep_m_col[k], "ref": my_ref["prepare_col"][k]}
                for k in MYSQL_COL_KEYS
                if prep_m_col[k] != my_ref["prepare_col"][k]
            }
            my_diff = {
                "compared": True,
                "version": my_ref["version"],
                "prepare_col_deltas": my_prep_deltas,
                "execute_33_col_deltas": my_exec_deltas,
                "error_match": True,
            }

        new_failures = production_failures[before_failures:]
        local_ok = len(new_failures) == 0
        details = {
            "wire_version": ver_label,
            "stmt_name": STMT_NAME,
            "portal_name": PORTAL_NAME,
            "mysql_prepare_col": prep_m_col,
            "mysql_prepare_type_ok": prep_m_type_ok,
            "sequence": seq,
            "mysql_after_pg_close": {"rows": res_m_after["rows"], "column": m_after_col},
            "mysql_closed_stmt": {
                "error_code": err_m_closed["error_code"],
                "sqlstate": err_m_closed["sqlstate"],
                "message": err_m_closed["message"],
            },
            "mysql_missing_stmt": {
                "error_code": err_m_missing["error_code"],
                "sqlstate": err_m_missing["sqlstate"],
                "message": err_m_missing["message"],
            },
            "pg_b_after_mysql_close": ["101"],
            "mysql_recovery": {"rows": rec_exec["rows"], "column": m_rec_col},
            "pg_diff": pg_diff,
            "mysql_diff": my_diff,
            "production_failure_count": len(new_failures),
            "production_failures": new_failures,
        }
        h.record_stage(
            case_id,
            "raw_wire_and_mysql_isolation",
            "dual",
            {
                "interleaved_order": seq["interleaved"]["order"],
                "local_ok": local_ok,
                "pg_diff": pg_diff,
                "mysql_diff": my_diff,
                "production_failure_count": len(new_failures),
            },
            capability=CAPABILITY,
        )
        return details, local_ok
    finally:
        if stmt_m_id is not None:
            try:
                mysql_m.stmt_close(stmt_m_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql_stmt_close({ver_label}): {redact_text(str(err))}")
        h.close_pg_wire(wire_a)
        h.close_pg_wire(wire_b)


def _run_libpq_prepared_sequence(
    h: CoexistHarness,
    pg_a: Any,
    pg_b: Any,
    *,
    label: str,
    mysql_m: MysqlWireClient | None = None,
    mysql_stmt_id: int | None = None,
    production_failures: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Run libpq PQprepare/PQdescribePrepared/PQexecPrepared/DEALLOCATE on A & B."""
    pa = h.pg_prepare(pg_a, STMT_NAME, PG_SQL_1, param_types=[OID_INT4])
    h.check(pa["status"] == PGRES_COMMAND_OK, f"{label}.A prepare failed: {pa}")
    pb = h.pg_prepare(pg_b, STMT_NAME, PG_SQL_1, param_types=[OID_INT4])
    h.check(pb["status"] == PGRES_COMMAND_OK, f"{label}.B prepare failed: {pb}")

    pm_a = h.pg_prepare(pg_a, MULTI_STMT_NAME, PG_SQL_2, param_types=[OID_INT4, OID_INT8])
    h.check(pm_a["status"] == PGRES_COMMAND_OK, f"{label}.A multi prepare failed: {pm_a}")

    da = h.pg_describe_prepared(pg_a, STMT_NAME)
    h.check(da["status"] == PGRES_COMMAND_OK and len(da["fields"]) == 1, f"{label}.A desc: {da}")
    da_field = _assert_pg_int_field(
        h, da["fields"][0], expected_oid=OID_INT4, expected_size=4, expected_format=0, expected_name="v", context=f"{label}.A.desc"
    )
    db = h.pg_describe_prepared(pg_b, STMT_NAME)
    h.check(db["status"] == PGRES_COMMAND_OK and len(db["fields"]) == 1, f"{label}.B desc: {db}")
    db_field = _assert_pg_int_field(
        h, db["fields"][0], expected_oid=OID_INT4, expected_size=4, expected_format=0, expected_name="v", context=f"{label}.B.desc"
    )
    dm = h.pg_describe_prepared(pg_a, MULTI_STMT_NAME)
    h.check(dm["status"] == PGRES_COMMAND_OK and len(dm["fields"]) == 2, f"{label}.A multi desc: {dm}")
    dm_f0 = _assert_pg_int_field(
        h, dm["fields"][0], expected_oid=OID_INT4, expected_size=4, expected_format=0, expected_name="a", context=f"{label}.A.multi_desc.a"
    )
    dm_f1 = _assert_pg_int_field(
        h, dm["fields"][1], expected_oid=OID_INT8, expected_size=8, expected_format=0, expected_name="b", context=f"{label}.A.multi_desc.b"
    )

    # Strict interleaved order: M(33) -> A(11) -> B(22) -> M(44)
    interleaved: dict[str, Any] = {"order": []}
    if mysql_m is not None and mysql_stmt_id is not None:
        rm1 = mysql_m.stmt_execute(mysql_stmt_id, [(MYSQL_TYPE_LONGLONG, 33)])
        h.check(bool(rm1["ok"]) and rm1["rows"] == [["33"]], f"{label}.M(33) failed: {rm1}")
        rm1_col, rm1_ok = _check_mysql_signed_col(
            h, rm1["columns"][0], expected_name="v", context=f"{label}.M(33)", production_failures=production_failures
        )
        interleaved["order"].append("M:33")
        interleaved["M_33"] = {"rows": rm1["rows"], "column": rm1_col, "type_ok": rm1_ok}

    ra1 = h.pg_exec_prepared(pg_a, STMT_NAME, param_values=["11"], param_formats=[0], result_format=0)
    h.check(ra1["status"] == PGRES_TUPLES_OK and ra1["rows_text"] == [["11"]], f"{label}.A(11): {ra1}")
    ra1_f = _assert_pg_int_field(
        h, ra1["fields"][0], expected_oid=OID_INT4, expected_size=4, expected_format=0, expected_name="v", context=f"{label}.A(11)"
    )
    interleaved["order"].append("A:11")
    interleaved["A_11"] = {"rows_text": ra1["rows_text"], "field": ra1_f, "tx_status": h.pg_tx_status(pg_a)}

    rb1 = h.pg_exec_prepared(pg_b, STMT_NAME, param_values=["22"], param_formats=[0], result_format=0)
    h.check(rb1["status"] == PGRES_TUPLES_OK and rb1["rows_text"] == [["22"]], f"{label}.B(22): {rb1}")
    rb1_f = _assert_pg_int_field(
        h, rb1["fields"][0], expected_oid=OID_INT4, expected_size=4, expected_format=0, expected_name="v", context=f"{label}.B(22)"
    )
    interleaved["order"].append("B:22")
    interleaved["B_22"] = {"rows_text": rb1["rows_text"], "field": rb1_f, "tx_status": h.pg_tx_status(pg_b)}

    if mysql_m is not None and mysql_stmt_id is not None:
        rm2 = mysql_m.stmt_execute(mysql_stmt_id, [(MYSQL_TYPE_LONGLONG, 44)])
        h.check(bool(rm2["ok"]) and rm2["rows"] == [["44"]], f"{label}.M(44) failed: {rm2}")
        rm2_col, rm2_ok = _check_mysql_signed_col(
            h, rm2["columns"][0], expected_name="v", context=f"{label}.M(44)", production_failures=production_failures
        )
        interleaved["order"].append("M:44")
        interleaved["M_44"] = {"rows": rm2["rows"], "column": rm2_col, "type_ok": rm2_ok}

    # 2-param [23, 20] execute (text, NULL, binary) on A
    rm_txt = h.pg_exec_prepared(
        pg_a, MULTI_STMT_NAME, param_values=["12", "90000000002"], param_formats=[0, 0], result_format=0
    )
    h.check(
        rm_txt["status"] == PGRES_TUPLES_OK and rm_txt["rows_text"] == [["12", "90000000002"]],
        f"{label}.A multi text: {rm_txt}",
    )
    rm_null = h.pg_exec_prepared(
        pg_a, MULTI_STMT_NAME, param_values=[None, "-90000000002"], param_formats=[0, 0], result_format=0
    )
    h.check(
        rm_null["status"] == PGRES_TUPLES_OK and rm_null["rows_text"] == [[None, "-90000000002"]],
        f"{label}.A multi null: {rm_null}",
    )
    bin_a = struct.pack("!i", -23)
    bin_b = struct.pack("!q", 90000000003)
    rm_bin = h.pg_exec_prepared(
        pg_a, MULTI_STMT_NAME, param_values=[bin_a, bin_b], param_formats=[1, 1], result_format=1
    )
    h.check(
        rm_bin["status"] == PGRES_TUPLES_OK and rm_bin["rows"] == [[bin_a.hex(), bin_b.hex()]],
        f"{label}.A multi bin: {rm_bin}",
    )
    _assert_pg_int_field(
        h, rm_bin["fields"][0], expected_oid=OID_INT4, expected_size=4, expected_format=1, expected_name="a", context=f"{label}.A.multi_bin.a"
    )
    _assert_pg_int_field(
        h, rm_bin["fields"][1], expected_oid=OID_INT8, expected_size=8, expected_format=1, expected_name="b", context=f"{label}.A.multi_bin.b"
    )

    # NULL rebind on A & M, binary int4(55) on B
    ra_null = h.pg_exec_prepared(pg_a, STMT_NAME, param_values=[None], param_formats=[0], result_format=0)
    h.check(ra_null["status"] == PGRES_TUPLES_OK and ra_null["rows_text"] == [[None]], f"{label}.A null: {ra_null}")
    ra_null_f = _assert_pg_int_field(
        h, ra_null["fields"][0], expected_oid=OID_INT4, expected_size=4, expected_format=0, expected_name="v", context=f"{label}.A.null"
    )
    bin_55 = struct.pack("!i", 55)
    rb_bin = h.pg_exec_prepared(pg_b, STMT_NAME, param_values=[bin_55], param_formats=[1], result_format=1)
    h.check(rb_bin["status"] == PGRES_TUPLES_OK and rb_bin["rows"] == [[bin_55.hex()]], f"{label}.B bin55: {rb_bin}")
    rb_bin_f = _assert_pg_int_field(
        h, rb_bin["fields"][0], expected_oid=OID_INT4, expected_size=4, expected_format=1, expected_name="v", context=f"{label}.B.bin55"
    )
    if mysql_m is not None and mysql_stmt_id is not None:
        rm_null_m = mysql_m.stmt_execute(mysql_stmt_id, [(MYSQL_TYPE_LONGLONG, None)])
        h.check(bool(rm_null_m["ok"]) and rm_null_m["rows"] == [[None]], f"{label}.M(NULL): {rm_null_m}")
        _check_mysql_signed_col(
            h, rm_null_m["columns"][0], expected_name="v", context=f"{label}.M(NULL)", production_failures=production_failures
        )

    # DEALLOCATE on PG A only -> 26000 on A; A recovers & rebuilds; B & M unaffected
    h.pg_exec_ok(pg_a, f"DEALLOCATE {STMT_NAME}")
    h.pg_exec_ok(pg_a, f"DEALLOCATE {MULTI_STMT_NAME}")
    err_a_desc = h.pg_describe_prepared(pg_a, STMT_NAME)
    h.check(
        err_a_desc["status"] == PGRES_FATAL_ERROR
        and err_a_desc["errors"]["C"] == "26000"
        and err_a_desc["rows"] == []
        and err_a_desc["fields"] == []
        and h.pg_tx_status(pg_a) == "I",
        f"{label}.A dealloc desc: {err_a_desc}",
    )
    err_a_exec = h.pg_exec_prepared(pg_a, STMT_NAME, param_values=["1"], param_formats=[0], result_format=0)
    h.check(
        err_a_exec["status"] == PGRES_FATAL_ERROR
        and err_a_exec["errors"]["C"] == "26000"
        and err_a_exec["rows"] == []
        and err_a_exec["fields"] == []
        and h.pg_tx_status(pg_a) == "I",
        f"{label}.A dealloc exec: {err_a_exec}",
    )
    rec_a = h.pg_exec_ok(pg_a, "SELECT 42::int4 AS v")
    h.check(rec_a["rows_text"] == [["42"]], f"{label}.A recovery: {rec_a}")
    re_pa = h.pg_prepare(pg_a, STMT_NAME, PG_SQL_1, param_types=[OID_INT4])
    h.check(re_pa["status"] == PGRES_COMMAND_OK, f"{label}.A re-prepare: {re_pa}")
    re_ea = h.pg_exec_prepared(pg_a, STMT_NAME, param_values=["70"], param_formats=[0], result_format=0)
    h.check(re_ea["status"] == PGRES_TUPLES_OK and re_ea["rows_text"] == [["70"]], f"{label}.A re-exec: {re_ea}")
    h.pg_exec_ok(pg_a, f"DEALLOCATE {STMT_NAME}")

    rb2 = h.pg_exec_prepared(pg_b, STMT_NAME, param_values=["26"], param_formats=[0], result_format=0)
    h.check(rb2["status"] == PGRES_TUPLES_OK and rb2["rows_text"] == [["26"]], f"{label}.B after A dealloc: {rb2}")
    h.pg_exec_ok(pg_b, f"DEALLOCATE {STMT_NAME}")

    return {
        "describe": {"A": da_field, "B": db_field, "multi": [dm_f0, dm_f1]},
        "interleaved": interleaved,
        "multi_exec": {
            "text": rm_txt["rows_text"],
            "null_mixed": rm_null["rows_text"],
            "binary_hex": rm_bin["rows"],
        },
        "rebind": {
            "pg_a_null": {"rows": ra_null["rows_text"], "field": ra_null_f},
            "pg_b_bin55": {"rows_hex": rb_bin["rows"], "field": rb_bin_f},
        },
        "pg_a_deallocated_describe": err_a_desc["errors"]["C"],
        "pg_a_deallocated_exec": err_a_exec["errors"]["C"],
        "pg_a_recovery_and_rebuild": {"simple": rec_a["rows_text"], "rebuilt": re_ea["rows_text"]},
        "pg_b_still_ok": rb2["rows_text"],
    }


def _run_libpq_prepared_isolation(
    h: CoexistHarness,
    mysql_m: MysqlWireClient,
    mode_label: str,
    extra_params: dict[str, str],
    pg_ref: dict[str, Any] | None,
    my_ref: dict[str, Any] | None,
    production_failures: list[dict[str, Any]],
) -> tuple[dict[str, Any], bool]:
    case_id = f"t12_libpq_prepared_isolation_{mode_label}"
    before_failures = len(production_failures)
    pg_a = h.open_pg(dbname=h.db_d, extra_params=extra_params)
    pg_b = h.open_pg(dbname=h.db_d, extra_params=extra_params)
    stmt_m_id: int | None = None
    try:
        pm = mysql_m.stmt_prepare(MYSQL_SQL_1)
        h.check(
            bool(pm["ok"]) and pm["num_params"] == 1 and pm["num_columns"] == 1 and pm["stmt_id"] > 0,
            f"{case_id}: MySQL prepare failed: {pm}",
        )
        stmt_m_id = pm["stmt_id"]
        pm_col, pm_type_ok = _check_mysql_signed_col(
            h,
            pm["column_defs"][0],
            expected_name="v",
            context=f"{case_id}.M.prepare_desc",
            production_failures=production_failures,
        )

        seq = _run_libpq_prepared_sequence(
            h,
            pg_a,
            pg_b,
            label=case_id,
            mysql_m=mysql_m,
            mysql_stmt_id=stmt_m_id,
            production_failures=production_failures,
        )

        # MySQL M still executes after PG A & PG B DEALLOCATE; then COM_STMT_CLOSE -> 1243/HY000
        rm_after = mysql_m.stmt_execute(stmt_m_id, [(MYSQL_TYPE_LONGLONG, 36)])
        h.check(bool(rm_after["ok"]) and rm_after["rows"] == [["36"]], f"{case_id}.M(36): {rm_after}")
        _check_mysql_signed_col(
            h,
            rm_after["columns"][0],
            expected_name="v",
            context=f"{case_id}.M(36)",
            production_failures=production_failures,
        )
        closed_id = stmt_m_id
        mysql_m.stmt_close(closed_id)
        stmt_m_id = None
        err_m_closed = mysql_m.stmt_execute(closed_id, [(MYSQL_TYPE_LONGLONG, 1)])
        h.check(
            not err_m_closed["ok"]
            and err_m_closed["error_code"] == 1243
            and err_m_closed["sqlstate"] == "HY000",
            f"{case_id}: MySQL closed err: {err_m_closed}",
        )
        rec_prep = mysql_m.stmt_prepare(MYSQL_SQL_1)
        h.check(bool(rec_prep["ok"]), f"{case_id}: MySQL rec prepare: {rec_prep}")
        stmt_m_id = rec_prep["stmt_id"]
        rec_exec = mysql_m.stmt_execute(stmt_m_id, [(MYSQL_TYPE_LONGLONG, 102)])
        h.check(bool(rec_exec["ok"]) and rec_exec["rows"] == [["102"]], f"{case_id}: MySQL rec exec: {rec_exec}")
        _check_mysql_signed_col(
            h,
            rec_exec["columns"][0],
            expected_name="v",
            context=f"{case_id}.M.recovery(102)",
            production_failures=production_failures,
        )
        mysql_m.stmt_close(stmt_m_id)
        stmt_m_id = None

        pg_diff: dict[str, Any] = {"compared": False}
        if pg_ref is not None and "libpq" in pg_ref:
            ref_lp = pg_ref["libpq"]
            h.check(seq["describe"] == ref_lp["describe"], f"{case_id}: libpq describe diff")
            h.check(seq["multi_exec"] == ref_lp["multi_exec"], f"{case_id}: libpq multi_exec diff")
            h.check(seq["rebind"] == ref_lp["rebind"], f"{case_id}: libpq rebind diff")
            h.check(
                seq["pg_a_deallocated_describe"] == ref_lp["pg_a_deallocated_describe"]
                and seq["pg_a_deallocated_exec"] == ref_lp["pg_a_deallocated_exec"]
                and seq["pg_b_still_ok"] == ref_lp["pg_b_still_ok"],
                f"{case_id}: libpq deallocate isolation diff",
            )
            pg_diff = {
                "compared": True,
                "server_version_num": pg_ref["server_version_num"],
                "exact_target_180006": pg_ref["exact_target_180006"],
                "libpq_match": True,
            }

        my_diff: dict[str, Any] = {"compared": False}
        if my_ref is not None:
            h.check(
                err_m_closed["error_code"] == my_ref["closed_err"]["error_code"]
                and err_m_closed["sqlstate"] == my_ref["closed_err"]["sqlstate"],
                f"{case_id}: MySQL closed err diff",
            )
            my_diff = {
                "compared": True,
                "version": my_ref["version"],
                "error_match": True,
                "execute_33_col_deltas": {
                    k: {"local": seq["interleaved"]["M_33"]["column"][k], "ref": my_ref["exec_33"]["column"][k]}
                    for k in MYSQL_COL_KEYS
                    if seq["interleaved"]["M_33"]["column"][k] != my_ref["exec_33"]["column"][k]
                },
            }

        new_failures = production_failures[before_failures:]
        local_ok = len(new_failures) == 0
        details = {
            "protocol_mode": mode_label,
            "negotiated_protocol_a": h.pq.protocol_version(pg_a),
            "negotiated_protocol_b": h.pq.protocol_version(pg_b),
            "mysql_prepare_col": pm_col,
            "mysql_prepare_type_ok": pm_type_ok,
            "sequence": seq,
            "mysql_m_after_pg_dealloc": rm_after["rows"],
            "mysql_closed_err": {
                "error_code": err_m_closed["error_code"],
                "sqlstate": err_m_closed["sqlstate"],
            },
            "pg_diff": pg_diff,
            "mysql_diff": my_diff,
            "production_failure_count": len(new_failures),
            "production_failures": new_failures,
        }
        h.record_stage(
            case_id,
            "libpq_and_mysql_isolation",
            "dual",
            {
                "protocol_mode": mode_label,
                "negotiated_protocol_a": details["negotiated_protocol_a"],
                "negotiated_protocol_b": details["negotiated_protocol_b"],
                "local_ok": local_ok,
                "pg_diff": pg_diff,
                "mysql_diff": my_diff,
                "production_failure_count": len(new_failures),
            },
            capability=CAPABILITY,
        )
        return details, local_ok
    finally:
        if stmt_m_id is not None:
            try:
                mysql_m.stmt_close(stmt_m_id)
            except Exception as err:
                h.cleanup_errors.append(f"libpq_mysql_stmt_close({mode_label}): {redact_text(str(err))}")
        h.close_pg(pg_a)
        h.close_pg(pg_b)


def _replay_pg_reference(h: CoexistHarness) -> tuple[dict[str, Any] | None, bool]:
    """Replay both libpq and RawPgWire (3.0 & 3.2) prepared/portal sequences on PG reference."""
    pg_ref_a = h.open_pg_reference()
    if pg_ref_a is None:
        return None, False
    pg_ref_b = h.open_pg_reference_extra()
    h.check(pg_ref_b is not None, "failed to open second PG reference connection")
    try:
        libpq_trace = _run_libpq_prepared_sequence(h, pg_ref_a, pg_ref_b, label="pg_ref.libpq")

        wire_traces: dict[str, Any] = {}
        dsn = os.environ.get("PG18_REFERENCE_DSN", "").strip()
        wire_params = _parse_pg_dsn_for_wire(dsn)
        if wire_params is not None:
            for ver, lbl in ((PROTOCOL_VERSION_30, "wire_3.0"), (PROTOCOL_VERSION_32, "wire_3.2")):
                wa = _open_pg_ref_wire(wire_params, ver)
                wb = _open_pg_ref_wire(wire_params, ver)
                if wa is None or wb is None:
                    if wa is not None:
                        wa.close()
                    if wb is not None:
                        wb.close()
                    continue
                try:
                    wire_traces[lbl] = _run_pg_wire_protocol_sequence(
                        h, wa, wb, label=f"pg_ref.{lbl}"
                    )
                    _wire_simple_ok(h, wb, "COMMIT", "I", context=f"pg_ref.{lbl}.B.commit")
                    wb.send_msg(b"C", build_close("S", STMT_NAME))
                    wb.send_msg(b"S", b"")
                    wb.read_until_ready()
                finally:
                    try:
                        wa.send_msg(b"X", b"")
                    except OSError:
                        pass
                    try:
                        wb.send_msg(b"X", b"")
                    except OSError:
                        pass
                    wa.close()
                    wb.close()

        ver_num = h.reference_info.get("pg", {}).get("server_version_num", "")
        exact_pg = h.mark_pg_reference_replayed("t12_pg_reference_replay")
        ref_data = {
            "version": h.reference_info.get("pg", {}).get("version", ""),
            "server_version_num": ver_num,
            "exact_target_180006": exact_pg,
            "libpq": libpq_trace,
            "wire": wire_traces,
        }
        h.record_stage(
            "t12_reference",
            "pg_reference_replay",
            "pg",
            {
                "server_version_num": ver_num,
                "exact_target_180006": exact_pg,
                "wire_modes_replayed": sorted(wire_traces.keys()),
                "libpq_replayed": True,
            },
            capability=CAPABILITY,
        )
        return ref_data, exact_pg
    finally:
        for conn in (pg_ref_a, pg_ref_b):
            if conn is not None:
                for sname in (STMT_NAME, MULTI_STMT_NAME):
                    try:
                        h.pg_exec(conn, f"DEALLOCATE {sname}")
                    except Exception:
                        pass
                h.close_pg(conn)


def _replay_mysql_reference(h: CoexistHarness) -> dict[str, Any] | None:
    """Replay COM_STMT_PREPARE/EXECUTE/CLOSE/error/recovery on MySQL 8 reference."""
    my_ref = h.open_mysql_reference()
    if my_ref is None:
        return None
    ref_id: int | None = None
    try:
        prep = my_ref.stmt_prepare(MYSQL_SQL_1)
        h.check(
            bool(prep["ok"]) and prep["num_params"] == 1 and prep["num_columns"] == 1,
            f"MySQL ref prepare failed: {prep}",
        )
        ref_id = prep["stmt_id"]
        prep_col, _ = _check_mysql_signed_col(
            h, prep["column_defs"][0], expected_name="v", context="mysql_ref.prepare"
        )
        e33 = my_ref.stmt_execute(ref_id, [(MYSQL_TYPE_LONGLONG, 33)])
        h.check(bool(e33["ok"]) and e33["rows"] == [["33"]], f"MySQL ref exec 33: {e33}")
        e33_col, _ = _check_mysql_signed_col(
            h, e33["columns"][0], expected_name="v", context="mysql_ref.exec_33"
        )
        e44 = my_ref.stmt_execute(ref_id, [(MYSQL_TYPE_LONGLONG, 44)])
        h.check(bool(e44["ok"]) and e44["rows"] == [["44"]], f"MySQL ref exec 44: {e44}")
        e_null = my_ref.stmt_execute(ref_id, [(MYSQL_TYPE_LONGLONG, None)])
        h.check(bool(e_null["ok"]) and e_null["rows"] == [[None]], f"MySQL ref exec NULL: {e_null}")
        e_null_col, _ = _check_mysql_signed_col(
            h, e_null["columns"][0], expected_name="v", context="mysql_ref.exec_null"
        )
        closed_id = ref_id
        my_ref.stmt_close(closed_id)
        ref_id = None

        err_closed = my_ref.stmt_execute(closed_id, [(MYSQL_TYPE_LONGLONG, 1)])
        h.check(
            not err_closed["ok"]
            and err_closed["error_code"] == 1243
            and err_closed["sqlstate"] == "HY000",
            f"MySQL ref closed err: {err_closed}",
        )
        err_missing = my_ref.stmt_execute(999999, [(MYSQL_TYPE_LONGLONG, 1)])
        h.check(
            not err_missing["ok"]
            and err_missing["error_code"] == 1243
            and err_missing["sqlstate"] == "HY000",
            f"MySQL ref missing err: {err_missing}",
        )
        rec_p = my_ref.stmt_prepare(MYSQL_SQL_1)
        h.check(bool(rec_p["ok"]), f"MySQL ref rec prepare: {rec_p}")
        ref_id = rec_p["stmt_id"]
        rec_e = my_ref.stmt_execute(ref_id, [(MYSQL_TYPE_LONGLONG, 102)])
        h.check(bool(rec_e["ok"]) and rec_e["rows"] == [["102"]], f"MySQL ref rec exec: {rec_e}")
        my_ref.stmt_close(ref_id)
        ref_id = None

        h.mark_mysql_reference_replayed("t12_mysql_reference_replay")
        ref_data = {
            "version": h.reference_info.get("mysql", {}).get("version", ""),
            "prepare_col": prep_col,
            "exec_33": {"rows": e33["rows"], "column": e33_col, "warnings": e33["warnings"]},
            "exec_null": {"rows": e_null["rows"], "column": e_null_col},
            "closed_err": {
                "error_code": err_closed["error_code"],
                "sqlstate": err_closed["sqlstate"],
            },
            "missing_err": {
                "error_code": err_missing["error_code"],
                "sqlstate": err_missing["sqlstate"],
            },
        }
        h.record_stage(
            "t12_reference",
            "mysql_reference_replay",
            "mysql",
            {
                "version": ref_data["version"],
                "prepare_col": prep_col,
                "exec_33_col": e33_col,
                "closed_err": ref_data["closed_err"],
            },
            capability=CAPABILITY,
        )
        return ref_data
    finally:
        if ref_id is not None:
            try:
                my_ref.stmt_close(ref_id)
            except Exception as err:
                h.cleanup_errors.append(f"mysql_ref_stmt_close: {redact_text(str(err))}")
        h.close_mysql(my_ref)


def main() -> None:
    pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid = parse_coexist_args()
    with CoexistHarness(
        TASK_ID, pg_port, mysql_port, db_d, db_e, evidence_dir, server_pid
    ) as h:
        pg_check = h.open_pg(dbname=db_d)
        mysql_m = h.open_mysql(database=db_d)
        h.configure_rc_isolation(pg_check, mysql_m)

        pg_ctx = h.capture_pg_session_context(pg_check)
        my_ctx = h.capture_mysql_session_context(mysql_m)
        h.check(pg_ctx["current_database"] == db_d, f"PG current_database: {pg_ctx}")
        h.check(pg_ctx["current_schema"] == "public", f"PG current_schema: {pg_ctx}")
        h.check(pg_ctx["tx_status"] == "I", f"PG initial tx_status: {pg_ctx}")
        h.check(my_ctx["database"] == db_d, f"MySQL database: {my_ctx}")
        h.check(my_ctx["autocommit"] == "1", f"MySQL autocommit: {my_ctx}")

        # Verify information_schema tables and initial fixture rows (ordered)
        is_tbls = h.mysql_ok(
            mysql_m,
            f"SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables "
            f"WHERE TABLE_SCHEMA IN ('{db_d}', '{db_e}') AND TABLE_NAME = 't' "
            f"ORDER BY TABLE_SCHEMA",
        )
        h.check(
            sorted(is_tbls["rows"]) == sorted([[db_d, "t"], [db_e, "t"]]),
            f"fixture catalog tables mismatch: {is_tbls['rows']}",
        )
        pg_pub_init = h.pg_read_ordered_rows(pg_check, "public.t")
        my_d_init = h.mysql_read_ordered_rows(mysql_m, db_d, "t")
        my_e_init = h.mysql_read_ordered_rows(mysql_m, db_e, "t")
        h.check(pg_pub_init["rows_text"] == [["1", "10"]], f"PG public.t init: {pg_pub_init}")
        h.check(my_d_init["rows"] == [["1", "10"]], f"MySQL D.t init: {my_d_init}")
        h.check(my_e_init["rows"] == [["1", "90"]], f"MySQL E.t init: {my_e_init}")

        h.record_case(
            "t12_same_server_identity_and_fixture",
            {
                "server_pid": server_pid,
                "pg_port": pg_port,
                "mysql_port": mysql_port,
                "db_d": db_d,
                "db_e": db_e,
                "pg_session": pg_ctx,
                "mysql_session": my_ctx,
                "initial_rows": {
                    "pg_public_t": pg_pub_init["rows_text"],
                    "mysql_d_t": my_d_init["rows"],
                    "mysql_e_t": my_e_init["rows"],
                },
            },
            category="probe",
            capability=CAPABILITY,
            dialect="dual",
            local_passed=True,
            cleanup_verified=True,
        )

        # Replay PG & MySQL references first so every local business case does real diff
        pg_ref, pg_ref_exact = _replay_pg_reference(h)
        my_ref = _replay_mysql_reference(h)

        production_failures: list[dict[str, Any]] = []
        business_case_ids: list[str] = []

        # 1) RawPgWire v3.0 & v3.2 + MySQL COM_STMT_*
        for ver, lbl in ((PROTOCOL_VERSION_30, "wire_3.0"), (PROTOCOL_VERSION_32, "wire_3.2")):
            cid = f"t12_raw_wire_prepared_portal_isolation_{lbl}"
            details, local_ok = _run_raw_wire_isolation(
                h, mysql_m, ver, lbl, pg_ref, my_ref, production_failures
            )
            pg_replayed = bool(details["pg_diff"].get("compared"))
            my_replayed = bool(details["mysql_diff"].get("compared"))
            if pg_replayed:
                h.mark_pg_reference_replayed(cid)
            if my_replayed:
                h.mark_mysql_reference_replayed(cid)
            both_replayed = pg_replayed and my_replayed
            both_exact = bool(pg_replayed and pg_ref_exact and my_replayed)
            h.record_case(
                cid,
                details,
                category="business",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=local_ok,
                reference_replayed=both_replayed,
                exact_reference_replayed=both_exact,
                cleanup_verified=False,
            )
            business_case_ids.append(cid)

        # 2) libpq default / 3.0 / 3.2 + MySQL COM_STMT_*
        for mode_label, extra_params in h.protocol_modes():
            cid = f"t12_libpq_prepared_isolation_{mode_label}"
            details, local_ok = _run_libpq_prepared_isolation(
                h, mysql_m, mode_label, extra_params, pg_ref, my_ref, production_failures
            )
            pg_replayed = bool(details["pg_diff"].get("compared"))
            my_replayed = bool(details["mysql_diff"].get("compared"))
            if pg_replayed:
                h.mark_pg_reference_replayed(cid)
            if my_replayed:
                h.mark_mysql_reference_replayed(cid)
            both_replayed = pg_replayed and my_replayed
            both_exact = bool(pg_replayed and pg_ref_exact and my_replayed)
            h.record_case(
                cid,
                details,
                category="business",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=local_ok,
                reference_replayed=both_replayed,
                exact_reference_replayed=both_exact,
                cleanup_verified=False,
            )
            business_case_ids.append(cid)

        # Close primary connections before independent post-run cleanup verification
        h.close_pg(pg_check)
        h.close_mysql(mysql_m)

        # 3) Independent post-run fixture & health verification
        ind_pg = h.open_pg(dbname=db_d)
        ind_my = h.open_mysql(database=db_d)
        try:
            pg_final = h.pg_read_ordered_rows(ind_pg, "public.t")
            my_d_final = h.mysql_read_ordered_rows(ind_my, db_d, "t")
            my_e_final = h.mysql_read_ordered_rows(ind_my, db_e, "t")
            h.check(pg_final["rows_text"] == [["1", "10"]], f"final PG public.t: {pg_final}")
            h.check(my_d_final["rows"] == [["1", "10"]], f"final MySQL D.t: {my_d_final}")
            h.check(my_e_final["rows"] == [["1", "90"]], f"final MySQL E.t: {my_e_final}")
            h.mark_cleanup_verified(business_case_ids)
            h.record_case(
                "t12_final_cleanup_check",
                {
                    "pg_public_t": pg_final["rows_text"],
                    "mysql_d_t": my_d_final["rows"],
                    "mysql_e_t": my_e_final["rows"],
                    "pg_tx_status": h.pg_tx_status(ind_pg),
                },
                category="cleanup",
                capability=CAPABILITY,
                dialect="dual",
                local_passed=True,
                cleanup_verified=True,
            )
        finally:
            h.close_pg(ind_pg)
            h.close_mysql(ind_my)

        # Never swallow real AsterSQL production failures: fail honestly after writing full evidence.
        if production_failures:
            first = production_failures[0]
            prep_fails = sum(1 for f in production_failures if f["context"].endswith(".prepare_desc"))
            exec_fails = len(production_failures) - prep_fails
            raise AssertionError(
                f"MySQL COM_STMT_PREPARE/EXECUTE column metadata production failure "
                f"({len(production_failures)} occurrences: prepare={prep_fails}, execute={exec_fails}); "
                f"first={first}"
            )

    print(
        json.dumps(
            {
                "task_id": TASK_ID,
                "passed": len(h.passed_cases),
                "unique": len(set(h.passed_cases)),
                "assertions": h.assertion_count,
                "unverified": h.unverified,
            },
            ensure_ascii=False,
        ),
        flush=True,
    )


if __name__ == "__main__":
    main()
