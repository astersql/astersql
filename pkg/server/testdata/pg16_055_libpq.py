# Copyright 2026 AsterSQL.
"""pg16_055: numeric[] (OID 1231 / elem 1700) four-direction & wire differential probe."""
from __future__ import annotations

import struct
from typing import Any

from pg16_libpq_common import (
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    Pg16Harness,
    RawPgWire,
    main_args,
    observe,
)

TASK_ID = "pg16_055"
TYPE_NAME = "numeric"
ARRAY_OID = 1231
ELEM_OID = 1700
WRONG_ELEM_OID = 23


def pack_numeric(text: str) -> bytes:
    if text in ("NaN", "Infinity", "-Infinity"):
        sign = {"NaN": 0xC000, "Infinity": 0xD000, "-Infinity": 0xF000}[text]
        dscale = 0 if text == "NaN" else 32
        return struct.pack("!HHHH", 0, 0, sign, dscale)
    negative = text.startswith("-")
    unsigned = text.lstrip("+-")
    integer, _, fraction = unsigned.partition(".")
    padded = integer.rjust((len(integer) + 3) // 4 * 4, "0") + fraction.ljust(
        (len(fraction) + 3) // 4 * 4, "0"
    )
    groups = [int(padded[i : i + 4]) for i in range(0, len(padded), 4)]
    weight = (len(integer) + 3) // 4 - 1
    while groups and groups[0] == 0:
        groups.pop(0)
        weight -= 1
    while groups and groups[-1] == 0:
        groups.pop()
    sign = 0x4000 if negative and groups else 0
    return struct.pack("!HhHH", len(groups), weight if groups else 0, sign, len(fraction)) + b"".join(
        struct.pack("!H", d) for d in groups
    )


def pack_array(
    dims: list[tuple[int, int]],
    elem_oid: int,
    elems: list[bytes | None],
    has_null: int | None = None,
) -> bytes:
    if has_null is None:
        has_null = 1 if any(e is None for e in elems) else 0
    out = bytearray(struct.pack("!iii", len(dims), has_null, elem_oid))
    for dim_len, lbound in dims:
        out.extend(struct.pack("!ii", dim_len, lbound))
    for elem in elems:
        if elem is None:
            out.extend(struct.pack("!i", -1))
        else:
            out.extend(struct.pack("!i", len(elem)))
            out.extend(elem)
    expected_len = 12 + 8 * len(dims) + sum(4 + (0 if e is None else len(e)) for e in elems)
    assert len(out) == expected_len
    return bytes(out)


def verify_binary_array_frame(
    raw: bytes,
    expected_dims: list[tuple[int, int]],
    expected_has_null: int,
    expected_elem_oid: int,
    expected_elems: list[bytes | None],
) -> None:
    assert len(raw) >= 12
    ndim, has_null, elem_oid = struct.unpack_from("!iii", raw, 0)
    assert (ndim, has_null, elem_oid) == (len(expected_dims), expected_has_null, expected_elem_oid)
    pos = 12
    for exp_dim, exp_lb in expected_dims:
        dim_len, lbound = struct.unpack_from("!ii", raw, pos)
        pos += 8
        assert (dim_len, lbound) == (exp_dim, exp_lb)
    for exp_elem in expected_elems:
        (elen,) = struct.unpack_from("!i", raw, pos)
        pos += 4
        if exp_elem is None:
            assert elen == -1
        else:
            assert elen == len(exp_elem)
            assert raw[pos : pos + elen] == exp_elem
            pos += elen
    assert pos == len(raw)


def raw_connect(h: Pg16Harness) -> RawPgWire:
    raw = h.raw_native()
    raw.send_startup(PROTOCOL_VERSION_30, [("user", "root"), ("database", h.database)])
    msgs = raw.read_until_ready()
    assert msgs and msgs[-1] == (b"Z", b"I"), msgs
    return raw


def assert_diff_four_dir(native_res: dict[str, Any], ref_res: dict[str, Any], label: str) -> None:
    for direction in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
        n = native_res["directions"][direction]
        r = ref_res["directions"][direction]
        assert n["status"] == r["status"], (label, direction)
        assert n["rows"] == r["rows"], (label, direction, n["rows"], r["rows"])
        assert n["rows_text"] == r["rows_text"], (label, direction, n["rows_text"], r["rows_text"])
        assert [(f["oid"], f["size"], f["mod"], f["format"]) for f in n["fields"]] == [
            (f["oid"], f["size"], f["mod"], f["format"]) for f in r["fields"]
        ], (label, direction)


def run_probe(h: Pg16Harness) -> None:
    conn = h.open_native()
    ref = h.open_reference()
    sql = f"SELECT $1::{TYPE_NAME}[] AS v"

    elems_1d: list[bytes | None] = [
        pack_numeric("12.340"),
        pack_numeric("-98765.4321"),
        pack_numeric("0.00"),
        None,
    ]
    elems_special: list[bytes | None] = [
        pack_numeric("NaN"),
        pack_numeric("Infinity"),
        pack_numeric("-Infinity"),
        None,
    ]
    elems_2d: list[bytes | None] = [
        pack_numeric("1.50"),
        pack_numeric("-2.25"),
        pack_numeric("0"),
        None,
    ]
    sample_text = "{12.340,-98765.4321,0.00,NULL}"
    sample_bin = pack_array([(4, 1)], ELEM_OID, elems_1d)

    cases: list[tuple[str, str | None, bytes | None, list[tuple[int, int]] | None, int, list[bytes | None] | None]] = [
        ("1d_null", sample_text, sample_bin, [(4, 1)], 1, elems_1d),
        ("specials", "{NaN,Infinity,-Infinity,NULL}", pack_array([(4, 1)], ELEM_OID, elems_special), [(4, 1)], 1, elems_special),
        ("empty", "{}", pack_array([], ELEM_OID, [], has_null=0), [], 0, []),
        ("2d_multi", "{{1.50,-2.25},{0,NULL}}", pack_array([(2, 1), (2, 1)], ELEM_OID, elems_2d), [(2, 1), (2, 1)], 1, elems_2d),
        ("whole_null", None, None, None, 0, None),
    ]

    for suffix, text_val, bin_val, exp_dims, exp_has_null, exp_elems in cases:
        stmt_name = f"{TASK_ID}_{suffix}"
        n_res = h.run_four_directions(conn, stmt_name, sql, ARRAY_OID, text_val, bin_val, text_val, bin_val)
        if bin_val is not None:
            for dkey in ("text_to_binary", "binary_to_binary"):
                got_bin = bytes.fromhex(n_res["directions"][dkey]["rows"][0][0])
                verify_binary_array_frame(got_bin, exp_dims or [], exp_has_null, ELEM_OID, exp_elems or [])
        if ref is not None:
            r_res = h.run_four_directions(ref, stmt_name, sql, ARRAY_OID, text_val, bin_val, text_val, bin_val)
            assert_diff_four_dir(n_res, r_res, suffix)

    zero_sql = f"SELECT $1::{TYPE_NAME}[] AS v WHERE false"
    zero_stmt = f"{TASK_ID}_zero"
    assert observe(h.pq, h.pq.prepare(conn, zero_stmt, zero_sql, [ARRAY_OID]))["status"] == PGRES_COMMAND_OK
    if ref is not None:
        assert observe(h.pq, h.pq.prepare(ref, zero_stmt, zero_sql, [ARRAY_OID]))["status"] == PGRES_COMMAND_OK
    for pfmt, pval in ((0, sample_text.encode("utf-8")), (1, sample_bin)):
        for rfmt in (0, 1):
            n_zero = observe(h.pq, h.pq.exec_prepared(conn, zero_stmt, [pval], [len(pval)], [pfmt], rfmt))
            assert n_zero["status"] == PGRES_TUPLES_OK and n_zero["rows"] == []
            assert n_zero["fields"][0]["oid"] == ARRAY_OID and n_zero["fields"][0]["format"] == rfmt
            if ref is not None:
                r_zero = observe(h.pq, h.pq.exec_prepared(ref, zero_stmt, [pval], [len(pval)], [pfmt], rfmt))
                assert n_zero["rows"] == r_zero["rows"] == []
                assert n_zero["fields"][0]["oid"] == r_zero["fields"][0]["oid"]
            h.record({"phase": "zero_rows", "pfmt": pfmt, "rfmt": rfmt, "fields": n_zero["fields"]})

    with raw_connect(h) as raw:
        raw.send_msg(b"Q", b"BEGIN\x00")
        assert raw.read_until_ready()[-1] == (b"Z", b"T")
        raw.send_msg(b"P", RawPgWire.build_parse("s_dual", sql, [ARRAY_OID]))
        raw.send_msg(b"B", RawPgWire.build_bind("p_text", "s_dual", [1], [sample_bin], [0]))
        raw.send_msg(b"B", RawPgWire.build_bind("p_bin", "s_dual", [1], [sample_bin], [1]))
        raw.send_msg(b"S", b"")
        bind_msgs = raw.read_until_ready()
        assert [t for t, _ in bind_msgs] == [b"1", b"2", b"2", b"Z"] and bind_msgs[-1] == (b"Z", b"T")

        raw.send_msg(b"D", RawPgWire.build_describe("P", "p_text"))
        raw.send_msg(b"D", RawPgWire.build_describe("P", "p_bin"))
        raw.send_msg(b"E", RawPgWire.build_execute("p_text", 0))
        raw.send_msg(b"E", RawPgWire.build_execute("p_bin", 0))
        raw.send_msg(b"C", RawPgWire.build_close("P", "p_text"))
        raw.send_msg(b"C", RawPgWire.build_close("P", "p_bin"))
        raw.send_msg(b"S", b"")
        exec_msgs = raw.read_until_ready()
        descs = [RawPgWire.parse_row_desc(b) for t, b in exec_msgs if t == b"T"]
        rows = [RawPgWire.parse_data_row(b) for t, b in exec_msgs if t == b"D"]
        assert len(descs) == 2 and len(rows) == 2
        assert descs[0][0]["oid"] == ARRAY_OID and descs[0][0]["format"] == 0
        assert descs[1][0]["oid"] == ARRAY_OID and descs[1][0]["format"] == 1
        assert rows[0][0] == sample_text.encode("utf-8")
        assert rows[1][0] is not None
        verify_binary_array_frame(rows[1][0], [(4, 1)], 1, ELEM_OID, elems_1d)
        raw.send_msg(b"Q", b"ROLLBACK\x00")
        assert raw.read_until_ready()[-1] == (b"Z", b"I")
        raw.send_msg(b"X", b"")
        h.record({"phase": "two_independent_portals", "ok": True})

    invalid_cases: list[tuple[str, bytes]] = [
        ("invalid_ndim_neg1", struct.pack("!iii", -1, 0, ELEM_OID)),
        ("invalid_ndim_7", struct.pack("!iii", 7, 0, ELEM_OID)),
        ("wrong_elem_oid", pack_array([(1, 1)], WRONG_ELEM_OID, [struct.pack("!i", 1)])),
        ("invalid_elem_len_neg2", struct.pack("!iiiiii", 1, 0, ELEM_OID, 1, 1, -2)),
        ("truncated_numeric_header", pack_array([(1, 1)], ELEM_OID, [b"\x00\x01\x00\x00"])),
        ("invalid_numeric_sign", pack_array([(1, 1)], ELEM_OID, [struct.pack("!HHHH", 0, 0, 0x1234, 0)])),
        ("invalid_numeric_digit", pack_array([(1, 1)], ELEM_OID, [struct.pack("!HhHHH", 1, 0, 0, 0, 10000)])),
    ]

    bad_stmt = f"{TASK_ID}_bad"
    assert observe(h.pq, h.pq.prepare(conn, bad_stmt, sql, [ARRAY_OID]))["status"] == PGRES_COMMAND_OK
    if ref is not None:
        assert observe(h.pq, h.pq.prepare(ref, bad_stmt, sql, [ARRAY_OID]))["status"] == PGRES_COMMAND_OK

    with raw_connect(h) as raw:
        raw.send_msg(b"P", RawPgWire.build_parse("s_bad", sql, [ARRAY_OID]))
        raw.send_msg(b"S", b"")
        assert raw.read_until_ready()[-1] == (b"Z", b"I")

        for case_name, bad_payload in invalid_cases:
            raw.send_msg(b"B", RawPgWire.build_bind("bad_portal", "s_bad", [1], [bad_payload], [1]))
            raw.send_msg(b"D", RawPgWire.build_describe("P", "bad_portal"))
            raw.send_msg(b"E", RawPgWire.build_execute("bad_portal", 0))
            raw.send_msg(b"S", b"")
            msgs = raw.read_until_ready()
            tags = [t for t, _ in msgs]
            assert b"E" in tags and b"2" not in tags and b"D" not in tags and b"C" not in tags, (case_name, msgs)
            assert msgs[-1] == (b"Z", b"I")

            raw.send_msg(b"D", RawPgWire.build_describe("P", "bad_portal"))
            raw.send_msg(b"S", b"")
            missing = raw.read_until_ready()
            assert [t for t, _ in missing] == [b"E", b"Z"]
            assert RawPgWire.parse_error_fields(missing[0][1]).get("C") == "34000"

            raw.send_msg(b"B", RawPgWire.build_bind("", "s_bad", [1], [sample_bin], [1]))
            raw.send_msg(b"E", RawPgWire.build_execute("", 0))
            raw.send_msg(b"S", b"")
            rec = raw.read_until_ready()
            assert [RawPgWire.parse_data_row(b)[0] for t, b in rec if t == b"D"] == [sample_bin]
            assert rec[-1] == (b"Z", b"I")

            raw.send_msg(b"Q", b"BEGIN\x00")
            assert raw.read_until_ready()[-1] == (b"Z", b"T")
            raw.send_msg(b"B", RawPgWire.build_bind("bad_portal_tx", "s_bad", [1], [bad_payload], [1]))
            raw.send_msg(b"S", b"")
            tx_msgs = raw.read_until_ready()
            assert b"E" in [t for t, _ in tx_msgs] and b"2" not in [t for t, _ in tx_msgs]
            assert tx_msgs[-1] == (b"Z", b"E")
            raw.send_msg(b"Q", b"ROLLBACK\x00")
            assert raw.read_until_ready()[-1] == (b"Z", b"I")

            n_err = observe(h.pq, h.pq.exec_prepared(conn, bad_stmt, [bad_payload], [len(bad_payload)], [1], 1))
            assert n_err["status"] == PGRES_FATAL_ERROR and n_err["rows"] == []
            assert h.exec_ok(conn, "SELECT 1::int4 AS ok")["rows_text"] == [["1"]]
            ref_state = None
            if ref is not None:
                r_err = observe(h.pq, h.pq.exec_prepared(ref, bad_stmt, [bad_payload], [len(bad_payload)], [1], 1))
                assert r_err["status"] == PGRES_FATAL_ERROR and r_err["rows"] == []
                assert h.exec_ok(ref, "SELECT 1::int4 AS ok")["rows_text"] == [["1"]]
                ref_state = r_err["errors"]["C"]
            h.record({"phase": "invalid_payload", "case": case_name, "native_sqlstate": n_err["errors"]["C"], "reference_sqlstate": ref_state})
        raw.send_msg(b"X", b"")


def main() -> None:
    port, database = main_args()
    with Pg16Harness(TASK_ID, port, database) as h:
        run_probe(h)


if __name__ == "__main__":
    main()
