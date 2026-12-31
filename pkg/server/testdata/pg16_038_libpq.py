# Copyright 2026 AsterSQL.
"""Task 38 (BINARY-VALUE-float8): 4-direction differential libpq probe for float8 (OID 701)."""
from __future__ import annotations

import os
import struct
import sys
from typing import Any

sys.dont_write_bytecode = True
_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TASK_ID = "pg16_038"
TYPE_OID = 701
TYPE_SIZE = 8
TYPE_MOD = -1
TABLE = "pg16_038_float8_t"

BIN_NEG_ZERO = b"\x80\x00\x00\x00\x00\x00\x00\x00"
BIN_POS_ZERO = b"\x00\x00\x00\x00\x00\x00\x00\x00"
BIN_PRECISE = struct.pack("!d", 1.2345678901234567)
BIN_NAN = b"\x7f\xf8\x00\x00\x00\x00\x00\x00"
BIN_POS_INF = b"\x7f\xf0\x00\x00\x00\x00\x00\x00"
BIN_NEG_INF = b"\xff\xf0\x00\x00\x00\x00\x00\x00"


def _field_sig(field: dict[str, Any]) -> tuple[Any, ...]:
    return (
        field["oid"],
        field["size"],
        field["mod"],
        field["format"],
        bool(field["table"]),
        field["attribute"],
    )


def _assert_diff(native_out: dict[str, Any], ref_out: dict[str, Any] | None, label: str) -> None:
    if ref_out is None:
        return
    assert native_out["status"] == ref_out["status"], (label, native_out, ref_out)
    assert [_field_sig(f) for f in native_out["fields"]] == [
        _field_sig(f) for f in ref_out["fields"]
    ], (label, native_out["fields"], ref_out["fields"])
    assert native_out["rows"] == ref_out["rows"], (label, native_out["rows"], ref_out["rows"])
    assert native_out["rows_text"] == ref_out["rows_text"], (
        label,
        native_out["rows_text"],
        ref_out["rows_text"],
    )


def _exec_param(
    h: Pg16Harness,
    conn: Any,
    sql: str,
    oids: list[int],
    vals: list[str | bytes | None],
    fmts: list[int],
    rfmt: int,
) -> dict[str, Any]:
    lens = [0 if v is None else len(v.encode("utf-8") if isinstance(v, str) else v) for v in vals]
    return observe(h.pq, h.pq.exec_params(conn, sql, oids, vals, lens, fmts, rfmt))


def _check_invalid_case(
    h: Pg16Harness,
    conn: Any,
    ref: Any | None,
    label: str,
    sql: str,
    pfmt: int,
    payload: bytes,
    allowed_states: set[str],
) -> None:
    for rfmt in (0, 1):
        out = _exec_param(h, conn, sql, [TYPE_OID], [payload], [pfmt], rfmt)
        assert out["status"] == 7, (label, "I", rfmt, out)
        assert out["errors"]["C"] in allowed_states, (label, "I", allowed_states, out)
        assert h.pq.transaction_status(conn) == 0
        h.exec_ok(conn, "SELECT 1::int4")

        if ref is not None:
            ref_out = _exec_param(h, ref, sql, [TYPE_OID], [payload], [pfmt], rfmt)
            assert ref_out["status"] == 7 and ref_out["errors"]["C"] in allowed_states, (label, ref_out)
            h.exec_ok(ref, "SELECT 1::int4")

        h.exec_cmd(conn, "BEGIN")
        assert h.pq.transaction_status(conn) == 2
        err_tx = _exec_param(h, conn, sql, [TYPE_OID], [payload], [pfmt], rfmt)
        assert err_tx["status"] == 7 and err_tx["errors"]["C"] in allowed_states, (label, "T->E", err_tx)
        assert h.pq.transaction_status(conn) == 3
        h.exec_err(conn, "SELECT 1::int4", "25P02")
        h.exec_cmd(conn, "ROLLBACK")
        assert h.pq.transaction_status(conn) == 0
        h.exec_ok(conn, "SELECT 1::int4")

        if ref is not None:
            h.exec_cmd(ref, "BEGIN")
            ref_tx = _exec_param(h, ref, sql, [TYPE_OID], [payload], [pfmt], rfmt)
            assert ref_tx["status"] == 7 and ref_tx["errors"]["C"] in allowed_states
            assert h.pq.transaction_status(ref) == 3
            h.exec_err(ref, "SELECT 1::int4", "25P02")
            h.exec_cmd(ref, "ROLLBACK")
            assert h.pq.transaction_status(ref) == 0
            h.exec_ok(ref, "SELECT 1::int4")

    h.record({"phase": "invalid_recovery", "case": label, "sqlstate": out["errors"]["C"]})


def _check_two_portals_raw(h: Pg16Harness, database: str) -> None:
    with h.raw_native() as w:
        w.send_startup(3 << 16, [("user", "root"), ("database", database)])
        assert w.read_until_ready()[-1] == (b"Z", b"I")

        w.send_msg(b"Q", b"BEGIN\x00")
        assert w.read_until_ready()[-1] == (b"Z", b"T")

        w.send_msg(b"P", RawPgWire.build_parse("s_f8_mix", "SELECT $1::float8 AS v", [TYPE_OID]))
        w.send_msg(b"B", RawPgWire.build_bind("p_f8_txt", "s_f8_mix", [0], [b"1.2345678901234567"], [0]))
        w.send_msg(b"B", RawPgWire.build_bind("p_f8_bin", "s_f8_mix", [1], [BIN_POS_INF], [1]))
        w.send_msg(b"D", RawPgWire.build_describe("P", "p_f8_txt"))
        w.send_msg(b"E", RawPgWire.build_execute("p_f8_txt", 0))
        w.send_msg(b"D", RawPgWire.build_describe("P", "p_f8_bin"))
        w.send_msg(b"E", RawPgWire.build_execute("p_f8_bin", 0))
        w.send_msg(b"C", RawPgWire.build_close("P", "p_f8_txt"))
        w.send_msg(b"C", RawPgWire.build_close("P", "p_f8_bin"))
        w.send_msg(b"C", RawPgWire.build_close("S", "s_f8_mix"))
        w.send_msg(b"S")
        msgs = w.read_until_ready()

        row_descs = [RawPgWire.parse_row_desc(body) for tag, body in msgs if tag == b"T"]
        data_rows = [RawPgWire.parse_data_row(body) for tag, body in msgs if tag == b"D"]
        errors = [RawPgWire.parse_error_fields(body) for tag, body in msgs if tag == b"E"]
        assert not errors, errors
        assert msgs[-1] == (b"Z", b"T")
        assert len(row_descs) == 2 and len(data_rows) == 2
        assert row_descs[0][0]["oid"] == TYPE_OID and row_descs[0][0]["format"] == 0
        assert row_descs[1][0]["oid"] == TYPE_OID and row_descs[1][0]["format"] == 1
        assert data_rows[0] == [b"1.2345678901234567"], data_rows[0]
        assert data_rows[1] == [BIN_POS_INF], data_rows[1]

        w.send_msg(b"Q", b"ROLLBACK\x00")
        assert w.read_until_ready()[-1] == (b"Z", b"I")
        w.send_msg(b"X")

    h.record({"phase": "two_portals_mixed_format", "portal_text": "1.2345678901234567", "portal_binary": BIN_POS_INF.hex()})


def main() -> None:
    port, database = main_args()
    with Pg16Harness(TASK_ID, port, database) as h:
        native = h.open_native()
        native_b = h.open_native()
        ref = h.open_reference()
        ref_b = h.open_reference()

        cases = [
            ("neg_zero", "-0.0", BIN_NEG_ZERO, "-0", BIN_NEG_ZERO),
            ("pos_zero", "0.0", BIN_POS_ZERO, "0", BIN_POS_ZERO),
            ("precise", "1.2345678901234567", BIN_PRECISE, "1.2345678901234567", BIN_PRECISE),
            ("nan", "NaN", BIN_NAN, "NaN", BIN_NAN),
            ("pos_inf", "Infinity", BIN_POS_INF, "Infinity", BIN_POS_INF),
            ("neg_inf", "-Infinity", BIN_NEG_INF, "-Infinity", BIN_NEG_INF),
        ]
        for idx, (name, text_in, bin_in, exp_txt, exp_bin) in enumerate(cases):
            n_res = h.run_four_directions(
                native, f"s_f8_expr_{idx}", "SELECT $1::float8 AS v", TYPE_OID, text_in, bin_in, exp_txt, exp_bin
            )
            f0 = n_res["describe"]["fields"][0]
            assert (f0["oid"], f0["size"], f0["mod"]) == (TYPE_OID, TYPE_SIZE, TYPE_MOD), f0
            if ref is not None:
                r_res = h.run_four_directions(
                    ref, f"s_f8_expr_{idx}", "SELECT $1::float8 AS v", TYPE_OID, text_in, bin_in, exp_txt, exp_bin
                )
                for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                    _assert_diff(n_res["directions"][dkey], r_res["directions"][dkey], f"{name}:{dkey}")

        # Real table column + explicit typed $1 parameter
        for side_conn in [c for c in (native, ref) if c is not None]:
            h.exec_cmd(side_conn, f"DROP TABLE IF EXISTS {TABLE}")
            h.exec_cmd(side_conn, f"CREATE TABLE {TABLE} (id int4 PRIMARY KEY, val float8)")
            h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}", side_conn)
            for row_id, val, fmt in [
                ("1", None, 0),
                ("2", "-0.0", 0),
                ("3", BIN_POS_ZERO, 1),
                ("4", "1.2345678901234567", 0),
                ("5", BIN_NAN, 1),
                ("6", BIN_POS_INF, 1),
                ("7", BIN_NEG_INF, 1),
            ]:
                ins = _exec_param(
                    h, side_conn, f"INSERT INTO {TABLE} (id, val) VALUES ($1::int4, $2::float8)",
                    [23, TYPE_OID], [row_id, val], [0, fmt], 0,
                )
                assert ins["status"] == 1, ins

        tbl_sql = f"SELECT val FROM {TABLE} WHERE val = $1::float8 ORDER BY id LIMIT 1"
        for idx, (name, text_in, bin_in, exp_txt, exp_bin) in enumerate([cases[2], cases[4], cases[5]]):
            n_tbl = h.run_four_directions(
                native, f"s_f8_tbl_{idx}", tbl_sql, TYPE_OID, text_in, bin_in, exp_txt, exp_bin
            )
            f0 = n_tbl["describe"]["fields"][0]
            assert f0["oid"] == TYPE_OID and f0["size"] == TYPE_SIZE and f0["mod"] == TYPE_MOD
            assert f0["table"] != 0 and f0["attribute"] == 2, f0
            if ref is not None:
                r_tbl = h.run_four_directions(
                    ref, f"s_f8_tbl_{idx}", tbl_sql, TYPE_OID, text_in, bin_in, exp_txt, exp_bin
                )
                for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                    _assert_diff(n_tbl["directions"][dkey], r_tbl["directions"][dkey], f"tbl:{name}:{dkey}")

        # Connection B fresh snapshot
        for rfmt, exp_rows in [
            (
                0,
                [
                    [None],
                    [b"-0".hex()],
                    [b"0".hex()],
                    [b"1.2345678901234567".hex()],
                    [b"NaN".hex()],
                    [b"Infinity".hex()],
                    [b"-Infinity".hex()],
                ],
            ),
            (
                1,
                [
                    [None],
                    [BIN_NEG_ZERO.hex()],
                    [BIN_POS_ZERO.hex()],
                    [BIN_PRECISE.hex()],
                    [BIN_NAN.hex()],
                    [BIN_POS_INF.hex()],
                    [BIN_NEG_INF.hex()],
                ],
            ),
        ]:
            nb = _exec_param(h, native_b, f"SELECT val FROM {TABLE} ORDER BY id", [], [], [], rfmt)
            assert nb["status"] == 2 and nb["rows"] == exp_rows, (rfmt, nb)
            if ref_b is not None:
                _assert_diff(nb, _exec_param(h, ref_b, f"SELECT val FROM {TABLE} ORDER BY id", [], [], [], rfmt), f"conn_b:{rfmt}")

        # Same statement re-bound
        for side_conn in [c for c in (native, ref) if c is not None]:
            assert observe(h.pq, h.pq.prepare(side_conn, "s_f8_rebind", "SELECT $1::float8 AS v", [TYPE_OID]))["status"] == 1
            for pfmt, rfmt, pval, expected in [
                (0, 0, "-0.0", "-0"),
                (1, 1, BIN_PRECISE, BIN_PRECISE.hex()),
                (0, 1, "-Infinity", BIN_NEG_INF.hex()),
                (1, 0, BIN_NAN, "NaN"),
                (0, 0, None, None),
                (1, 1, None, None),
            ]:
                plen = 0 if pval is None else len(pval.encode("utf-8") if isinstance(pval, str) else pval)
                out = observe(h.pq, h.pq.exec_prepared(side_conn, "s_f8_rebind", [pval], [plen], [pfmt], rfmt))
                assert out["status"] == 2
                got = out["rows_text"][0][0] if rfmt == 0 else out["rows"][0][0]
                assert got == expected, (pfmt, rfmt, expected, got)

        _check_two_portals_raw(h, database)

        # Typed NULL, all-NULL, zero rows
        n_null = h.run_four_directions(native, "s_f8_null", "SELECT $1::float8 AS v", TYPE_OID, None, None, None, None)
        if ref is not None:
            r_null = h.run_four_directions(ref, "s_f8_null", "SELECT $1::float8 AS v", TYPE_OID, None, None, None, None)
            for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                _assert_diff(n_null["directions"][dkey], r_null["directions"][dkey], f"null:{dkey}")

        for rfmt in (0, 1):
            all_null_n = _exec_param(h, native, f"SELECT val FROM {TABLE} WHERE val IS NULL", [], [], [], rfmt)
            assert all_null_n["status"] == 2 and all_null_n["rows"] == [[None]]
            zero_n = _exec_param(h, native, f"SELECT val FROM {TABLE} WHERE 1 = 0", [], [], [], rfmt)
            assert zero_n["status"] == 2 and zero_n["rows"] == []
            assert zero_n["fields"][0]["oid"] == TYPE_OID and zero_n["fields"][0]["table"] != 0
            if ref is not None:
                _assert_diff(all_null_n, _exec_param(h, ref, f"SELECT val FROM {TABLE} WHERE val IS NULL", [], [], [], rfmt), f"all_null:{rfmt}")
                _assert_diff(zero_n, _exec_param(h, ref, f"SELECT val FROM {TABLE} WHERE 1 = 0", [], [], [], rfmt), f"zero:{rfmt}")

        # Invalid text & binary payloads
        _check_invalid_case(h, native, ref, "invalid_text", "SELECT $1::float8", 0, b"not_float8", {"22P02"})
        _check_invalid_case(h, native, ref, "overflow_text", "SELECT $1::float8", 0, b"1e400", {"22003"})
        _check_invalid_case(h, native, ref, "binary_short_4b", "SELECT $1::float8", 1, b"\x00\x00\x00\x01", {"08P01"})
        _check_invalid_case(h, native, ref, "binary_long_12b", "SELECT $1::float8", 1, b"\x00" * 12, {"22P03"})

        print(f"{TASK_ID} ok: float8 (OID {TYPE_OID}) 4-direction differential passed (ref={ref is not None})", flush=True)


if __name__ == "__main__":
    main()
