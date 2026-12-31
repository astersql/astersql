# Copyright 2026 AsterSQL.
"""Task 32 (BINARY-VALUE-bool): 4-direction differential libpq probe for bool (OID 16)."""
from __future__ import annotations

import os
import sys
from typing import Any

sys.dont_write_bytecode = True
_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TASK_ID = "pg16_032"
TYPE_OID = 16
TYPE_SIZE = 1
TYPE_MOD = -1
TABLE = "pg16_032_bool_t"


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
        # 1. Idle (I) recovery
        out = _exec_param(h, conn, sql, [TYPE_OID], [payload], [pfmt], rfmt)
        assert out["status"] == 7, (label, "I", rfmt, out)
        assert out["errors"]["C"] in allowed_states, (label, "I", allowed_states, out)
        assert h.pq.transaction_status(conn) == 0, (label, "I", h.pq.transaction_status(conn))
        rec = h.exec_ok(conn, "SELECT 1::int4")
        assert rec["rows_text"] == [["1"]], (label, "I recovery", rec)

        if ref is not None:
            ref_out = _exec_param(h, ref, sql, [TYPE_OID], [payload], [pfmt], rfmt)
            assert ref_out["status"] == 7, (label, "ref I", ref_out)
            assert ref_out["errors"]["C"] in allowed_states, (label, "ref I", ref_out)
            assert out["errors"]["C"] == ref_out["errors"]["C"], (
                label,
                "sqlstate diff",
                out["errors"]["C"],
                ref_out["errors"]["C"],
            )
            h.exec_ok(ref, "SELECT 1::int4")

        # 2. Transaction T -> E -> ROLLBACK -> I recovery
        h.exec_cmd(conn, "BEGIN")
        assert h.pq.transaction_status(conn) == 2
        err_tx = _exec_param(h, conn, sql, [TYPE_OID], [payload], [pfmt], rfmt)
        assert err_tx["status"] == 7, (label, "T->E", err_tx)
        assert err_tx["errors"]["C"] in allowed_states, (label, "T->E", err_tx)
        assert h.pq.transaction_status(conn) == 3, (label, "expected E", h.pq.transaction_status(conn))
        h.exec_err(conn, "SELECT 1::int4", "25P02")
        assert h.pq.transaction_status(conn) == 3
        h.exec_cmd(conn, "ROLLBACK")
        assert h.pq.transaction_status(conn) == 0
        h.exec_ok(conn, "SELECT 1::int4")

        if ref is not None:
            h.exec_cmd(ref, "BEGIN")
            ref_tx = _exec_param(h, ref, sql, [TYPE_OID], [payload], [pfmt], rfmt)
            assert ref_tx["status"] == 7 and ref_tx["errors"]["C"] == err_tx["errors"]["C"]
            assert h.pq.transaction_status(ref) == 3
            h.exec_err(ref, "SELECT 1::int4", "25P02")
            h.exec_cmd(ref, "ROLLBACK")
            assert h.pq.transaction_status(ref) == 0
            h.exec_ok(ref, "SELECT 1::int4")

    h.record({"phase": "invalid_recovery", "case": label, "sqlstate": out["errors"]["C"]})


def _check_two_portals_raw(h: Pg16Harness, database: str) -> None:
    with h.raw_native() as w:
        w.send_startup(3 << 16, [("user", "root"), ("database", database)])
        startup = w.read_until_ready()
        assert startup and startup[-1] == (b"Z", b"I"), startup

        w.send_msg(b"Q", b"BEGIN\x00")
        beg = w.read_until_ready()
        assert beg and beg[-1] == (b"Z", b"T"), beg

        w.send_msg(b"P", RawPgWire.build_parse("s_bool_mix", "SELECT $1::bool AS v", [TYPE_OID]))
        w.send_msg(b"B", RawPgWire.build_bind("p_bool_txt", "s_bool_mix", [0], [b"false"], [0]))
        w.send_msg(b"B", RawPgWire.build_bind("p_bool_bin", "s_bool_mix", [1], [b"\x01"], [1]))
        w.send_msg(b"D", RawPgWire.build_describe("P", "p_bool_txt"))
        w.send_msg(b"E", RawPgWire.build_execute("p_bool_txt", 0))
        w.send_msg(b"D", RawPgWire.build_describe("P", "p_bool_bin"))
        w.send_msg(b"E", RawPgWire.build_execute("p_bool_bin", 0))
        w.send_msg(b"C", RawPgWire.build_close("P", "p_bool_txt"))
        w.send_msg(b"C", RawPgWire.build_close("P", "p_bool_bin"))
        w.send_msg(b"C", RawPgWire.build_close("S", "s_bool_mix"))
        w.send_msg(b"S")
        msgs = w.read_until_ready()

        row_descs = [RawPgWire.parse_row_desc(body) for tag, body in msgs if tag == b"T"]
        data_rows = [RawPgWire.parse_data_row(body) for tag, body in msgs if tag == b"D"]
        errors = [RawPgWire.parse_error_fields(body) for tag, body in msgs if tag == b"E"]
        assert not errors, errors
        assert msgs[-1] == (b"Z", b"T"), msgs
        assert len(row_descs) == 2 and len(data_rows) == 2, (row_descs, data_rows)
        assert row_descs[0][0]["oid"] == TYPE_OID and row_descs[0][0]["format"] == 0, row_descs[0]
        assert row_descs[1][0]["oid"] == TYPE_OID and row_descs[1][0]["format"] == 1, row_descs[1]
        assert data_rows[0] == [b"f"], data_rows[0]
        assert data_rows[1] == [b"\x01"], data_rows[1]

        w.send_msg(b"Q", b"ROLLBACK\x00")
        rb = w.read_until_ready()
        assert rb and rb[-1] == (b"Z", b"I"), rb
        w.send_msg(b"X")

    h.record({"phase": "two_portals_mixed_format", "portal_text": "f", "portal_binary": "01"})


def main() -> None:
    port, database = main_args()
    with Pg16Harness(TASK_ID, port, database) as h:
        native = h.open_native()
        native_b = h.open_native()
        ref = h.open_reference()
        ref_b = h.open_reference()

        # 1. Four-direction scalar value verification (independent input & output assertions)
        cases = [
            ("false", "false", b"\x00", "f", b"\x00"),
            ("true", "true", b"\x01", "t", b"\x01"),
            ("nonzero_true", "t", b"\x7f", "t", b"\x01"),
        ]
        for idx, (name, text_in, bin_in, exp_txt, exp_bin) in enumerate(cases):
            n_res = h.run_four_directions(
                native,
                f"s_bool_expr_{idx}",
                "SELECT $1::bool AS v",
                TYPE_OID,
                text_in,
                bin_in,
                exp_txt,
                exp_bin,
            )
            f0 = n_res["describe"]["fields"][0]
            assert (f0["oid"], f0["size"], f0["mod"]) == (TYPE_OID, TYPE_SIZE, TYPE_MOD), f0
            if ref is not None:
                r_res = h.run_four_directions(
                    ref,
                    f"s_bool_expr_{idx}",
                    "SELECT $1::bool AS v",
                    TYPE_OID,
                    text_in,
                    bin_in,
                    exp_txt,
                    exp_bin,
                )
                for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                    _assert_diff(n_res["directions"][dkey], r_res["directions"][dkey], f"{name}:{dkey}")

        # 2. Real table column + explicit typed $1 parameter + connection B visibility
        for side_conn in [c for c in (native, ref) if c is not None]:
            h.exec_cmd(side_conn, f"DROP TABLE IF EXISTS {TABLE}")
            h.exec_cmd(side_conn, f"CREATE TABLE {TABLE} (id int4 PRIMARY KEY, val bool)")
            h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}", side_conn)
            # Row 1: NULL (tests first-row NULL when ordered by id)
            ins_null = _exec_param(
                h, side_conn, f"INSERT INTO {TABLE} (id, val) VALUES ($1::int4, $2::bool)",
                [23, TYPE_OID], ["1", None], [0, 0], 0,
            )
            assert ins_null["status"] == 1, ins_null
            # Row 2: false via text input
            ins_f = _exec_param(
                h, side_conn, f"INSERT INTO {TABLE} (id, val) VALUES ($1::int4, $2::bool)",
                [23, TYPE_OID], ["2", "false"], [0, 0], 0,
            )
            assert ins_f["status"] == 1, ins_f
            # Row 3: true via binary input
            ins_t = _exec_param(
                h, side_conn, f"INSERT INTO {TABLE} (id, val) VALUES ($1::int4, $2::bool)",
                [23, TYPE_OID], ["3", b"\x01"], [0, 1], 0,
            )
            assert ins_t["status"] == 1, ins_t

        tbl_sql = f"SELECT val FROM {TABLE} WHERE val = $1::bool ORDER BY id LIMIT 1"
        for idx, (name, text_in, bin_in, exp_txt, exp_bin) in enumerate(cases[:2]):
            n_tbl = h.run_four_directions(
                native, f"s_bool_tbl_{idx}", tbl_sql, TYPE_OID, text_in, bin_in, exp_txt, exp_bin
            )
            f0 = n_tbl["describe"]["fields"][0]
            assert f0["oid"] == TYPE_OID and f0["size"] == TYPE_SIZE and f0["mod"] == TYPE_MOD
            assert f0["table"] != 0 and f0["attribute"] == 2, f0
            if ref is not None:
                r_tbl = h.run_four_directions(
                    ref, f"s_bool_tbl_{idx}", tbl_sql, TYPE_OID, text_in, bin_in, exp_txt, exp_bin
                )
                for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                    _assert_diff(n_tbl["directions"][dkey], r_tbl["directions"][dkey], f"tbl:{name}:{dkey}")

        # Connection B fresh snapshot in text and binary
        for rfmt, exp_rows in [
            (0, [[None], ["66"], ["74"]]),
            (1, [[None], ["00"], ["01"]]),
        ]:
            nb = _exec_param(h, native_b, f"SELECT val FROM {TABLE} ORDER BY id", [], [], [], rfmt)
            assert nb["status"] == 2 and nb["rows"] == exp_rows, (rfmt, nb)
            assert nb["fields"][0]["oid"] == TYPE_OID and nb["fields"][0]["format"] == rfmt
            if ref_b is not None:
                rb = _exec_param(h, ref_b, f"SELECT val FROM {TABLE} ORDER BY id", [], [], [], rfmt)
                _assert_diff(nb, rb, f"conn_b:{rfmt}")

        # 3. Same statement re-bound with different values and alternating formats
        for side_conn in [c for c in (native, ref) if c is not None]:
            prep = observe(h.pq, h.pq.prepare(side_conn, "s_bool_rebind", "SELECT $1::bool AS v", [TYPE_OID]))
            assert prep["status"] == 1, prep
            rebind_seq = [
                (0, 0, "true", "t"),
                (1, 1, b"\x00", "00"),
                (0, 1, "false", "00"),
                (1, 0, b"\x01", "t"),
                (0, 0, None, None),
                (1, 1, None, None),
            ]
            for pfmt, rfmt, pval, expected in rebind_seq:
                plen = 0 if pval is None else len(pval.encode("utf-8") if isinstance(pval, str) else pval)
                out = observe(
                    h.pq, h.pq.exec_prepared(side_conn, "s_bool_rebind", [pval], [plen], [pfmt], rfmt)
                )
                assert out["status"] == 2, (pfmt, rfmt, out)
                assert out["fields"][0]["oid"] == TYPE_OID and out["fields"][0]["format"] == rfmt
                got = out["rows_text"][0][0] if rfmt == 0 else out["rows"][0][0]
                assert got == expected, (pfmt, rfmt, expected, got)

        _check_two_portals_raw(h, database)

        # 4. Typed NULL, first-row NULL, all-NULL, zero rows (stable RowDescription)
        n_null = h.run_four_directions(
            native, "s_bool_null", "SELECT $1::bool AS v", TYPE_OID, None, None, None, None
        )
        assert n_null["describe"]["fields"][0]["oid"] == TYPE_OID
        if ref is not None:
            r_null = h.run_four_directions(
                ref, "s_bool_null", "SELECT $1::bool AS v", TYPE_OID, None, None, None, None
            )
            for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                _assert_diff(n_null["directions"][dkey], r_null["directions"][dkey], f"null:{dkey}")

        for rfmt in (0, 1):
            all_null_n = _exec_param(h, native, f"SELECT val FROM {TABLE} WHERE val IS NULL", [], [], [], rfmt)
            assert all_null_n["status"] == 2 and all_null_n["rows"] == [[None]], all_null_n
            assert all_null_n["fields"][0]["oid"] == TYPE_OID and all_null_n["fields"][0]["mod"] == TYPE_MOD

            zero_n = _exec_param(h, native, f"SELECT val FROM {TABLE} WHERE 1 = 0", [], [], [], rfmt)
            assert zero_n["status"] == 2 and zero_n["rows"] == [], zero_n
            assert zero_n["fields"][0]["oid"] == TYPE_OID and zero_n["fields"][0]["mod"] == TYPE_MOD
            assert zero_n["fields"][0]["table"] != 0

            if ref is not None:
                all_null_r = _exec_param(h, ref, f"SELECT val FROM {TABLE} WHERE val IS NULL", [], [], [], rfmt)
                _assert_diff(all_null_n, all_null_r, f"all_null:{rfmt}")
                zero_r = _exec_param(h, ref, f"SELECT val FROM {TABLE} WHERE 1 = 0", [], [], [], rfmt)
                _assert_diff(zero_n, zero_r, f"zero_rows:{rfmt}")

        # 5. Invalid text & invalid binary payloads in isolated I and T->E->ROLLBACK->I recovery
        _check_invalid_case(h, native, ref, "invalid_text_maybe", "SELECT $1::bool", 0, b"maybe", {"22P02"})
        _check_invalid_case(h, native, ref, "invalid_binary_empty", "SELECT $1::bool", 1, b"", {"08P01"})
        _check_invalid_case(h, native, ref, "invalid_binary_long", "SELECT $1::bool", 1, b"\x00\x01", {"22P03"})

        print(f"{TASK_ID} ok: bool (OID {TYPE_OID}) 4-direction differential passed (ref={ref is not None})", flush=True)


if __name__ == "__main__":
    main()
