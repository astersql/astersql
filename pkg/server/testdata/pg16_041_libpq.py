# Copyright 2026 AsterSQL.
"""Task 41 (BINARY-VALUE-bpchar): 4-direction differential libpq probe for bpchar/char(6) (OID 1042)."""
from __future__ import annotations

import os
import sys
from typing import Any

sys.dont_write_bytecode = True
_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TASK_ID = "pg16_041"
TYPE_OID = 1042
TYPE_SIZE = -1
CHAR6_MOD = 10  # 6 + 4 (VARHDRSZ)
TABLE = "pg16_041_bpchar_t"

UTF8_RAW = "你好"
UTF8_PADDED = "你好    "  # 2 chars + 4 spaces = 6 chars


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


def _check_raw_portals_and_text_nul(h: Pg16Harness, database: str) -> None:
    utf8_padded_bytes = UTF8_PADDED.encode("utf-8")
    with h.raw_native() as w:
        w.send_startup(3 << 16, [("user", "root"), ("database", database)])
        assert w.read_until_ready()[-1] == (b"Z", b"I")

        w.send_msg(b"Q", b"BEGIN\x00")
        assert w.read_until_ready()[-1] == (b"Z", b"T")

        w.send_msg(b"P", RawPgWire.build_parse("s_bp_mix", "SELECT $1::char(6) AS v", [TYPE_OID]))
        w.send_msg(b"B", RawPgWire.build_bind("p_bp_txt", "s_bp_mix", [0], [b"ab"], [0]))
        w.send_msg(b"B", RawPgWire.build_bind("p_bp_bin", "s_bp_mix", [1], [UTF8_RAW.encode("utf-8")], [1]))
        w.send_msg(b"D", RawPgWire.build_describe("P", "p_bp_txt"))
        w.send_msg(b"E", RawPgWire.build_execute("p_bp_txt", 0))
        w.send_msg(b"D", RawPgWire.build_describe("P", "p_bp_bin"))
        w.send_msg(b"E", RawPgWire.build_execute("p_bp_bin", 0))
        w.send_msg(b"C", RawPgWire.build_close("P", "p_bp_txt"))
        w.send_msg(b"C", RawPgWire.build_close("P", "p_bp_bin"))
        w.send_msg(b"C", RawPgWire.build_close("S", "s_bp_mix"))
        w.send_msg(b"S")
        msgs = w.read_until_ready()

        row_descs = [RawPgWire.parse_row_desc(body) for tag, body in msgs if tag == b"T"]
        data_rows = [RawPgWire.parse_data_row(body) for tag, body in msgs if tag == b"D"]
        errors = [RawPgWire.parse_error_fields(body) for tag, body in msgs if tag == b"E"]
        assert not errors, errors
        assert msgs[-1] == (b"Z", b"T")
        assert len(row_descs) == 2 and len(data_rows) == 2
        assert row_descs[0][0]["oid"] == TYPE_OID and row_descs[0][0]["mod"] == CHAR6_MOD and row_descs[0][0]["format"] == 0
        assert row_descs[1][0]["oid"] == TYPE_OID and row_descs[1][0]["mod"] == CHAR6_MOD and row_descs[1][0]["format"] == 1
        assert data_rows[0] == [b"ab    "], data_rows[0]
        assert data_rows[1] == [utf8_padded_bytes], data_rows[1]

        w.send_msg(b"Q", b"ROLLBACK\x00")
        assert w.read_until_ready()[-1] == (b"Z", b"I")

        # Raw wire embedded NUL in text format
        w.send_msg(b"P", RawPgWire.build_parse("s_bp_nul", "SELECT $1::char(6) AS v", [TYPE_OID]))
        w.send_msg(b"B", RawPgWire.build_bind("", "s_bp_nul", [0], [b"a\x00b"], [0]))
        w.send_msg(b"E", RawPgWire.build_execute("", 0))
        w.send_msg(b"S")
        err_msgs = w.read_until_ready()
        errs = [RawPgWire.parse_error_fields(body) for tag, body in err_msgs if tag == b"E"]
        assert errs and errs[0].get("C") == "22021", err_msgs
        assert err_msgs[-1] == (b"Z", b"I"), err_msgs

        w.send_msg(b"Q", b"SELECT 1::int4\x00")
        rec = w.read_until_ready()
        assert any(tag == b"D" for tag, _ in rec) and rec[-1] == (b"Z", b"I"), rec
        w.send_msg(b"X")

    h.record({"phase": "two_portals_and_raw_nul", "typmod": CHAR6_MOD})


def main() -> None:
    port, database = main_args()
    with Pg16Harness(TASK_ID, port, database) as h:
        native = h.open_native()
        native_b = h.open_native()
        ref = h.open_reference()
        ref_b = h.open_reference()

        cases = [
            ("padded_ascii", "ab", b"ab", "ab    ", b"ab    "),
            ("empty_padded", "", b"", "      ", b"      "),
            ("utf8_padded", UTF8_RAW, UTF8_RAW.encode("utf-8"), UTF8_PADDED, UTF8_PADDED.encode("utf-8")),
            ("exact_6", "abcdef", b"abcdef", "abcdef", b"abcdef"),
        ]
        for idx, (name, text_in, bin_in, exp_txt, exp_bin) in enumerate(cases):
            n_res = h.run_four_directions(
                native, f"s_bp_expr_{idx}", "SELECT $1::char(6) AS v", TYPE_OID, text_in, bin_in, exp_txt, exp_bin
            )
            f0 = n_res["describe"]["fields"][0]
            assert (f0["oid"], f0["size"], f0["mod"]) == (TYPE_OID, TYPE_SIZE, CHAR6_MOD), f0
            if ref is not None:
                r_res = h.run_four_directions(
                    ref, f"s_bp_expr_{idx}", "SELECT $1::char(6) AS v", TYPE_OID, text_in, bin_in, exp_txt, exp_bin
                )
                for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                    _assert_diff(n_res["directions"][dkey], r_res["directions"][dkey], f"{name}:{dkey}")

        # Real table column char(6) + explicit typed $1 parameter
        for side_conn in [c for c in (native, ref) if c is not None]:
            h.exec_cmd(side_conn, f"DROP TABLE IF EXISTS {TABLE}")
            h.exec_cmd(side_conn, f"CREATE TABLE {TABLE} (id int4 PRIMARY KEY, val char(6))")
            h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}", side_conn)
            for row_id, val, fmt in [
                ("1", None, 0),
                ("2", "ab", 0),
                ("3", UTF8_RAW.encode("utf-8"), 1),
                ("4", b"abcdef", 1),
            ]:
                ins = _exec_param(
                    h, side_conn, f"INSERT INTO {TABLE} (id, val) VALUES ($1::int4, $2::bpchar)",
                    [23, TYPE_OID], [row_id, val], [0, fmt], 0,
                )
                assert ins["status"] == 1, ins

        tbl_sql = f"SELECT val FROM {TABLE} WHERE val = $1::bpchar ORDER BY id LIMIT 1"
        for idx, (name, text_in, bin_in, exp_txt, exp_bin) in enumerate([cases[0], cases[2], cases[3]]):
            n_tbl = h.run_four_directions(
                native, f"s_bp_tbl_{idx}", tbl_sql, TYPE_OID, text_in, bin_in, exp_txt, exp_bin
            )
            f0 = n_tbl["describe"]["fields"][0]
            assert (f0["oid"], f0["size"], f0["mod"]) == (TYPE_OID, TYPE_SIZE, CHAR6_MOD), f0
            assert f0["table"] != 0 and f0["attribute"] == 2, f0
            if ref is not None:
                r_tbl = h.run_four_directions(
                    ref, f"s_bp_tbl_{idx}", tbl_sql, TYPE_OID, text_in, bin_in, exp_txt, exp_bin
                )
                for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                    _assert_diff(n_tbl["directions"][dkey], r_tbl["directions"][dkey], f"tbl:{name}:{dkey}")

        # Connection B fresh snapshot
        exp_hex_rows = [
            [None],
            [b"ab    ".hex()],
            [UTF8_PADDED.encode("utf-8").hex()],
            [b"abcdef".hex()],
        ]
        for rfmt in (0, 1):
            nb = _exec_param(h, native_b, f"SELECT val FROM {TABLE} ORDER BY id", [], [], [], rfmt)
            assert nb["status"] == 2 and nb["rows"] == exp_hex_rows, (rfmt, nb)
            assert nb["fields"][0]["mod"] == CHAR6_MOD
            if ref_b is not None:
                _assert_diff(nb, _exec_param(h, ref_b, f"SELECT val FROM {TABLE} ORDER BY id", [], [], [], rfmt), f"conn_b:{rfmt}")

        # Same statement re-bound
        for side_conn in [c for c in (native, ref) if c is not None]:
            assert observe(h.pq, h.pq.prepare(side_conn, "s_bp_rebind", "SELECT $1::char(6) AS v", [TYPE_OID]))["status"] == 1
            for pfmt, rfmt, pval, expected in [
                (0, 0, "ab", "ab    "),
                (1, 1, UTF8_RAW.encode("utf-8"), UTF8_PADDED.encode("utf-8").hex()),
                (0, 1, "", b"      ".hex()),
                (1, 0, b"xy", "xy    "),
                (0, 0, None, None),
                (1, 1, None, None),
            ]:
                plen = 0 if pval is None else len(pval.encode("utf-8") if isinstance(pval, str) else pval)
                out = observe(h.pq, h.pq.exec_prepared(side_conn, "s_bp_rebind", [pval], [plen], [pfmt], rfmt))
                assert out["status"] == 2 and out["fields"][0]["mod"] == CHAR6_MOD
                got = out["rows_text"][0][0] if rfmt == 0 else out["rows"][0][0]
                assert got == expected, (pfmt, rfmt, expected, got)

        _check_raw_portals_and_text_nul(h, database)

        # Typed NULL, all-NULL, zero rows (stable RowDescription with typmod 10)
        n_null = h.run_four_directions(native, "s_bp_null", "SELECT $1::char(6) AS v", TYPE_OID, None, None, None, None)
        assert n_null["describe"]["fields"][0]["mod"] == CHAR6_MOD
        if ref is not None:
            r_null = h.run_four_directions(ref, "s_bp_null", "SELECT $1::char(6) AS v", TYPE_OID, None, None, None, None)
            for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                _assert_diff(n_null["directions"][dkey], r_null["directions"][dkey], f"null:{dkey}")

        for rfmt in (0, 1):
            all_null_n = _exec_param(h, native, f"SELECT val FROM {TABLE} WHERE val IS NULL", [], [], [], rfmt)
            assert all_null_n["status"] == 2 and all_null_n["rows"] == [[None]]
            assert all_null_n["fields"][0]["mod"] == CHAR6_MOD
            zero_n = _exec_param(h, native, f"SELECT val FROM {TABLE} WHERE 1 = 0", [], [], [], rfmt)
            assert zero_n["status"] == 2 and zero_n["rows"] == []
            assert zero_n["fields"][0]["oid"] == TYPE_OID and zero_n["fields"][0]["mod"] == CHAR6_MOD
            if ref is not None:
                _assert_diff(all_null_n, _exec_param(h, ref, f"SELECT val FROM {TABLE} WHERE val IS NULL", [], [], [], rfmt), f"all_null:{rfmt}")
                _assert_diff(zero_n, _exec_param(h, ref, f"SELECT val FROM {TABLE} WHERE 1 = 0", [], [], [], rfmt), f"zero:{rfmt}")

        # Invalid UTF-8 & NUL byte rejected
        _check_invalid_case(h, native, ref, "invalid_utf8_text", "SELECT $1::char(6)", 0, b"\xff\xfe", {"22021"})
        _check_invalid_case(h, native, ref, "invalid_utf8_binary", "SELECT $1::char(6)", 1, b"\xff\xfe", {"22021"})
        _check_invalid_case(h, native, ref, "embedded_nul_binary", "SELECT $1::char(6)", 1, b"a\x00b", {"22021"})

        print(f"{TASK_ID} ok: bpchar/char(6) (OID {TYPE_OID}, typmod {CHAR6_MOD}) 4-direction differential passed (ref={ref is not None})", flush=True)


if __name__ == "__main__":
    main()
