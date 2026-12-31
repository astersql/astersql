# Copyright 2026 AsterSQL.
"""Task 44 (BINARY-VALUE-time): 4-direction differential libpq probe for time (OID 1083)."""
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

TASK_ID = "pg16_044"
TYPE_OID = 1083
TYPE_SIZE = 8
TYPE_MOD = -1
TIME3_MOD = 3
TABLE = "pg16_044_time_t"

BIN_MIDNIGHT = struct.pack("!q", 0)
BIN_MAX_US = struct.pack("!q", (23 * 3600 + 59 * 60 + 59) * 1_000_000 + 123456)
BIN_MS3 = struct.pack("!q", (12 * 3600 + 34 * 60 + 56) * 1_000_000 + 789000)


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

        w.send_msg(b"P", RawPgWire.build_parse("s_time_mix", "SELECT $1::time AS v", [TYPE_OID]))
        w.send_msg(b"B", RawPgWire.build_bind("p_time_txt", "s_time_mix", [0], [b"00:00:00"], [0]))
        w.send_msg(b"B", RawPgWire.build_bind("p_time_bin", "s_time_mix", [1], [BIN_MAX_US], [1]))
        w.send_msg(b"D", RawPgWire.build_describe("P", "p_time_txt"))
        w.send_msg(b"E", RawPgWire.build_execute("p_time_txt", 0))
        w.send_msg(b"D", RawPgWire.build_describe("P", "p_time_bin"))
        w.send_msg(b"E", RawPgWire.build_execute("p_time_bin", 0))
        w.send_msg(b"C", RawPgWire.build_close("P", "p_time_txt"))
        w.send_msg(b"C", RawPgWire.build_close("P", "p_time_bin"))
        w.send_msg(b"C", RawPgWire.build_close("S", "s_time_mix"))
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
        assert data_rows[0] == [b"00:00:00"], data_rows[0]
        assert data_rows[1] == [BIN_MAX_US], data_rows[1]

        w.send_msg(b"Q", b"ROLLBACK\x00")
        assert w.read_until_ready()[-1] == (b"Z", b"I")
        w.send_msg(b"X")

    h.record({"phase": "two_portals_mixed_format", "portal_text": "00:00:00", "portal_binary": BIN_MAX_US.hex()})


def main() -> None:
    port, database = main_args()
    with Pg16Harness(TASK_ID, port, database) as h:
        native = h.open_native()
        native_b = h.open_native()
        ref = h.open_reference()
        ref_b = h.open_reference()

        cases = [
            ("midnight", "00:00:00", BIN_MIDNIGHT, "00:00:00", BIN_MIDNIGHT),
            ("max_us", "23:59:59.123456", BIN_MAX_US, "23:59:59.123456", BIN_MAX_US),
            ("ms3", "12:34:56.789", BIN_MS3, "12:34:56.789", BIN_MS3),
        ]
        for idx, (name, text_in, bin_in, exp_txt, exp_bin) in enumerate(cases):
            n_res = h.run_four_directions(
                native, f"s_time_expr_{idx}", "SELECT $1::time AS v", TYPE_OID, text_in, bin_in, exp_txt, exp_bin
            )
            f0 = n_res["describe"]["fields"][0]
            assert (f0["oid"], f0["size"], f0["mod"]) == (TYPE_OID, TYPE_SIZE, TYPE_MOD), f0
            if ref is not None:
                r_res = h.run_four_directions(
                    ref, f"s_time_expr_{idx}", "SELECT $1::time AS v", TYPE_OID, text_in, bin_in, exp_txt, exp_bin
                )
                for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                    _assert_diff(n_res["directions"][dkey], r_res["directions"][dkey], f"{name}:{dkey}")

        # time(3) precision typmod == 3 across all four directions
        n_t3 = h.run_four_directions(
            native, "s_time3_expr", "SELECT $1::time(3) AS v", TYPE_OID, "12:34:56.789", BIN_MS3, "12:34:56.789", BIN_MS3
        )
        f_t3 = n_t3["describe"]["fields"][0]
        assert (f_t3["oid"], f_t3["size"], f_t3["mod"]) == (TYPE_OID, TYPE_SIZE, TIME3_MOD), f_t3
        if ref is not None:
            r_t3 = h.run_four_directions(
                ref, "s_time3_expr", "SELECT $1::time(3) AS v", TYPE_OID, "12:34:56.789", BIN_MS3, "12:34:56.789", BIN_MS3
            )
            for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                _assert_diff(n_t3["directions"][dkey], r_t3["directions"][dkey], f"time3:{dkey}")

        # Real table column (time and time(3)) + explicit typed $1 parameter
        for side_conn in [c for c in (native, ref) if c is not None]:
            h.exec_cmd(side_conn, f"DROP TABLE IF EXISTS {TABLE}")
            h.exec_cmd(side_conn, f"CREATE TABLE {TABLE} (id int4 PRIMARY KEY, val time, val3 time(3))")
            h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}", side_conn)
            for row_id, val, val3, fmt in [
                ("1", None, None, 0),
                ("2", "00:00:00", "00:00:00", 0),
                ("3", BIN_MAX_US, BIN_MS3, 1),
            ]:
                ins = _exec_param(
                    h, side_conn, f"INSERT INTO {TABLE} (id, val, val3) VALUES ($1::int4, $2::time, $3::time)",
                    [23, TYPE_OID, TYPE_OID], [row_id, val, val3], [0, fmt, fmt], 0,
                )
                assert ins["status"] == 1, ins

        tbl_sql = f"SELECT val FROM {TABLE} WHERE val = $1::time ORDER BY id LIMIT 1"
        for idx, (name, text_in, bin_in, exp_txt, exp_bin) in enumerate(cases[:2]):
            n_tbl = h.run_four_directions(
                native, f"s_time_tbl_{idx}", tbl_sql, TYPE_OID, text_in, bin_in, exp_txt, exp_bin
            )
            f0 = n_tbl["describe"]["fields"][0]
            assert (f0["oid"], f0["size"], f0["mod"]) == (TYPE_OID, TYPE_SIZE, TYPE_MOD), f0
            assert f0["table"] != 0 and f0["attribute"] == 2, f0
            if ref is not None:
                r_tbl = h.run_four_directions(
                    ref, f"s_time_tbl_{idx}", tbl_sql, TYPE_OID, text_in, bin_in, exp_txt, exp_bin
                )
                for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                    _assert_diff(n_tbl["directions"][dkey], r_tbl["directions"][dkey], f"tbl:{name}:{dkey}")

        # Connection B fresh snapshot (including time(3) typmod == 3)
        for rfmt, exp_rows in [
            (
                0,
                [
                    [None, None],
                    [b"00:00:00".hex(), b"00:00:00".hex()],
                    [b"23:59:59.123456".hex(), b"12:34:56.789".hex()],
                ],
            ),
            (
                1,
                [
                    [None, None],
                    [BIN_MIDNIGHT.hex(), BIN_MIDNIGHT.hex()],
                    [BIN_MAX_US.hex(), BIN_MS3.hex()],
                ],
            ),
        ]:
            nb = _exec_param(h, native_b, f"SELECT val, val3 FROM {TABLE} ORDER BY id", [], [], [], rfmt)
            assert nb["status"] == 2 and nb["rows"] == exp_rows, (rfmt, nb)
            assert nb["fields"][0]["mod"] == TYPE_MOD and nb["fields"][1]["mod"] == TIME3_MOD
            if ref_b is not None:
                _assert_diff(nb, _exec_param(h, ref_b, f"SELECT val, val3 FROM {TABLE} ORDER BY id", [], [], [], rfmt), f"conn_b:{rfmt}")

        # Same statement re-bound
        for side_conn in [c for c in (native, ref) if c is not None]:
            assert observe(h.pq, h.pq.prepare(side_conn, "s_time_rebind", "SELECT $1::time AS v", [TYPE_OID]))["status"] == 1
            for pfmt, rfmt, pval, expected in [
                (0, 0, "00:00:00", "00:00:00"),
                (1, 1, BIN_MAX_US, BIN_MAX_US.hex()),
                (0, 1, "12:34:56.789", BIN_MS3.hex()),
                (1, 0, BIN_MIDNIGHT, "00:00:00"),
                (0, 0, None, None),
                (1, 1, None, None),
            ]:
                plen = 0 if pval is None else len(pval.encode("utf-8") if isinstance(pval, str) else pval)
                out = observe(h.pq, h.pq.exec_prepared(side_conn, "s_time_rebind", [pval], [plen], [pfmt], rfmt))
                assert out["status"] == 2
                got = out["rows_text"][0][0] if rfmt == 0 else out["rows"][0][0]
                assert got == expected, (pfmt, rfmt, expected, got)

        _check_two_portals_raw(h, database)

        # Typed NULL, all-NULL, zero rows
        n_null = h.run_four_directions(native, "s_time_null", "SELECT $1::time AS v", TYPE_OID, None, None, None, None)
        if ref is not None:
            r_null = h.run_four_directions(ref, "s_time_null", "SELECT $1::time AS v", TYPE_OID, None, None, None, None)
            for dkey in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
                _assert_diff(n_null["directions"][dkey], r_null["directions"][dkey], f"null:{dkey}")

        for rfmt in (0, 1):
            all_null_n = _exec_param(h, native, f"SELECT val, val3 FROM {TABLE} WHERE val IS NULL", [], [], [], rfmt)
            assert all_null_n["status"] == 2 and all_null_n["rows"] == [[None, None]]
            zero_n = _exec_param(h, native, f"SELECT val, val3 FROM {TABLE} WHERE 1 = 0", [], [], [], rfmt)
            assert zero_n["status"] == 2 and zero_n["rows"] == []
            assert zero_n["fields"][0]["mod"] == TYPE_MOD and zero_n["fields"][1]["mod"] == TIME3_MOD
            if ref is not None:
                _assert_diff(all_null_n, _exec_param(h, ref, f"SELECT val, val3 FROM {TABLE} WHERE val IS NULL", [], [], [], rfmt), f"all_null:{rfmt}")
                _assert_diff(zero_n, _exec_param(h, ref, f"SELECT val, val3 FROM {TABLE} WHERE 1 = 0", [], [], [], rfmt), f"zero:{rfmt}")

        # Invalid text & binary payloads
        _check_invalid_case(h, native, ref, "invalid_hour_25", "SELECT $1::time", 0, b"25:00:00", {"22008", "22007"})
        _check_invalid_case(h, native, ref, "invalid_text", "SELECT $1::time", 0, b"not-a-time", {"22007"})
        _check_invalid_case(h, native, ref, "binary_short_4b", "SELECT $1::time", 1, b"\x00\x00\x00\x01", {"08P01"})
        _check_invalid_case(h, native, ref, "binary_long_12b", "SELECT $1::time", 1, b"\x00" * 12, {"22P03"})

        print(f"{TASK_ID} ok: time (OID {TYPE_OID}) 4-direction differential passed (ref={ref is not None})", flush=True)


if __name__ == "__main__":
    main()
