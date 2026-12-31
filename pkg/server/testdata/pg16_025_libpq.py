# Copyright 2026 AsterSQL.
"""Task 25 (BINARY-BIND-FORMAT): Independent C=0/1/N and R=0/1/M combinations, mixed portals, invalid format/count rejection."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_binary_probe_025"
PROTOCOLS = (("3.0", 0x00030000), ("3.2", 0x00030002))


def _tag(t: bytes) -> str:
    return t.decode("ascii")


def _drain_ready(w: RawPgWire) -> list[tuple[str, bytes]]:
    return [(_tag(t), b) for t, b in w.read_until_ready()]


def _open_raw(h: Pg16Harness, database: str, proto_int: int) -> RawPgWire:
    w = h.raw_native(timeout=5.0)
    w.send_startup(
        proto_int,
        [
            ("user", "root"),
            ("database", database),
            ("client_encoding", "UTF8"),
            ("TimeZone", "UTC"),
        ],
    )
    msgs = _drain_ready(w)
    assert any(t == "Z" and b == b"I" for t, b in msgs), msgs
    return w


def _seed_table(h: Pg16Harness, conn) -> None:
    h.exec_cmd(conn, f"DROP TABLE IF EXISTS {TABLE}")
    h.exec_cmd(conn, f"CREATE TABLE {TABLE} (id integer PRIMARY KEY, v text)")
    h.exec_cmd(conn, f"INSERT INTO {TABLE} VALUES (1, 'one'), (2, 'two')")


def _resolve_formats(spec: list[int], count: int) -> list[int]:
    if not spec:
        return [0] * count
    if len(spec) == 1:
        return [spec[0]] * count
    return list(spec)


def _encode_param(oid: int, fmt: int, val: int | str) -> bytes:
    if oid == 23:
        return struct.pack("!i", int(val)) if fmt == 1 else str(val).encode("utf-8")
    return str(val).encode("utf-8")


def _run_wire_bind_formats(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    with _open_raw(h, database, proto_int) as w:
        try:
            # Prepare 2-param, 2-col SELECT (int4, text)
            w.send_msg(
                b"P",
                w.build_parse("s_fmt", f"SELECT id, v FROM {TABLE} WHERE id = $1 AND v = $2", [23, 25]),
            )
            w.send_msg(b"S", b"")
            assert [t for t, _ in _drain_ready(w)] == ["1", "Z"]

            param_specs = ([], [0], [1], [0, 1], [1, 0])
            result_specs = ([], [0], [1], [0, 1], [1, 0])
            combos_checked = 0
            for c_spec in param_specs:
                p_fmts = _resolve_formats(c_spec, 2)
                p_vals = [_encode_param(23, p_fmts[0], 1), _encode_param(25, p_fmts[1], "one")]
                for r_spec in result_specs:
                    r_fmts = _resolve_formats(r_spec, 2)
                    w.send_msg(b"B", w.build_bind("", "s_fmt", c_spec, p_vals, r_spec))
                    w.send_msg(b"D", w.build_describe("P", ""))
                    w.send_msg(b"E", w.build_execute("", 0))
                    w.send_msg(b"S", b"")
                    msgs = _drain_ready(w)
                    assert [t for t, _ in msgs] == ["2", "T", "D", "C", "Z"], (c_spec, r_spec, msgs)
                    desc = w.parse_row_desc(msgs[1][1])
                    assert [f["format"] for f in desc] == r_fmts, (c_spec, r_spec, desc)
                    cols = w.parse_data_row(msgs[2][1])
                    exp_id = struct.pack("!i", 1) if r_fmts[0] == 1 else b"1"
                    exp_v = b"one"
                    assert cols == [exp_id, exp_v], (c_spec, r_spec, cols)
                    combos_checked += 1

            # Zero-param SELECT with R=[1] (binary broadcast)
            w.send_msg(b"P", w.build_parse("s_zero_p", f"SELECT id FROM {TABLE} WHERE id = 2", []))
            w.send_msg(b"B", w.build_bind("", "s_zero_p", [], [], [1]))
            w.send_msg(b"D", w.build_describe("P", ""))
            w.send_msg(b"E", w.build_execute("", 0))
            w.send_msg(b"S", b"")
            zp_msgs = _drain_ready(w)
            assert [t for t, _ in zp_msgs] == ["1", "2", "T", "D", "C", "Z"], zp_msgs
            assert w.parse_row_desc(zp_msgs[2][1])[0]["format"] == 1
            assert w.parse_data_row(zp_msgs[3][1]) == [struct.pack("!i", 2)]

            # Zero-result UPDATE with C=[1] binary param & R=[]
            w.send_msg(b"P", w.build_parse("s_zero_r", f"UPDATE {TABLE} SET v = $2 WHERE id = $1", [23, 25]))
            w.send_msg(b"B", w.build_bind("", "s_zero_r", [1], [struct.pack("!i", 2), b"two_bin"], []))
            w.send_msg(b"D", w.build_describe("P", ""))
            w.send_msg(b"E", w.build_execute("", 0))
            w.send_msg(b"S", b"")
            zr_msgs = _drain_ready(w)
            assert [t for t, _ in zr_msgs] == ["1", "2", "n", "C", "Z"], zr_msgs
            assert zr_msgs[3][1].rstrip(b"\x00") == b"UPDATE 1"
            h.exec_cmd(conn_b, f"UPDATE {TABLE} SET v = 'two' WHERE id = 2")

            # Mixed portal formats concurrently in T + repeated unnamed Bind isolation
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")
            w.send_msg(b"B", w.build_bind("p_txt", "s_fmt", [0, 0], [b"1", b"one"], [0, 0]))
            w.send_msg(b"B", w.build_bind("p_bin", "s_fmt", [1, 1], [struct.pack("!i", 2), b"two"], [1, 1]))
            w.send_msg(b"D", w.build_describe("P", "p_txt"))
            w.send_msg(b"E", w.build_execute("p_txt", 0))
            w.send_msg(b"D", w.build_describe("P", "p_bin"))
            w.send_msg(b"E", w.build_execute("p_bin", 0))
            w.send_msg(b"S", b"")
            mix = _drain_ready(w)
            assert [t for t, _ in mix] == ["2", "2", "T", "D", "C", "T", "D", "C", "Z"], mix
            assert [f["format"] for f in w.parse_row_desc(mix[2][1])] == [0, 0]
            assert w.parse_data_row(mix[3][1]) == [b"1", b"one"]
            assert [f["format"] for f in w.parse_row_desc(mix[5][1])] == [1, 1]
            assert w.parse_data_row(mix[6][1]) == [struct.pack("!i", 2), b"two"]
            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            # Invalid Bind format/count cases -> E(08P01), no '2', trailing write skipped until Sync
            bad_binds = [
                ("bad_param_fmt_2", w.build_bind("p_bad", "s_fmt", [2], [b"1", b"one"], [])),
                ("bad_result_fmt_2", w.build_bind("p_bad", "s_fmt", [], [b"1", b"one"], [2])),
                ("bad_param_fmt_count", w.build_bind("p_bad", "s_fmt", [0, 0, 0], [b"1", b"one"], [])),
                ("bad_param_val_count", w.build_bind("p_bad", "s_fmt", [0], [b"1"], [])),
                ("bad_result_fmt_count", w.build_bind("p_bad", "s_fmt", [], [b"1", b"one"], [0, 0, 0])),
            ]
            bad_codes = {}
            for label, payload in bad_binds:
                w.send_msg(b"B", payload)
                w.send_msg(b"P", w.build_parse("s_side", f"INSERT INTO {TABLE} VALUES (99, 'bad')", []))
                w.send_msg(b"B", w.build_bind("p_side", "s_side", [], [], []))
                w.send_msg(b"E", w.build_execute("p_side", 0))
                w.send_msg(b"S", b"")
                err_msgs = _drain_ready(w)
                assert [t for t, _ in err_msgs] == ["E", "Z"], (label, err_msgs)
                assert err_msgs[-1][1] == b"I"
                code = w.parse_error_fields(err_msgs[0][1]).get("C")
                assert code == "08P01", (label, code)
                bad_codes[label] = code
                assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
                    ["1", "one"],
                    ["2", "two"],
                ]

            h.record(
                {
                    "case": "binary_bind_format_matrix",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "combos_checked": combos_checked,
                    "zero_param_and_zero_result_ok": True,
                    "mixed_portals_isolated": True,
                    "bad_bind_sqlstates": bad_codes,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_four_dir(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    h.run_four_directions(
        conn_a,
        "s_four_025",
        f"SELECT id FROM {TABLE} WHERE id = $1",
        23,
        "1",
        struct.pack("!i", 1),
        "1",
        struct.pack("!i", 1),
    )
    assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
        ["1", "one"],
        ["2", "two"],
    ]
    h.record({"case": "bind_format_libpq_4dir", "side": side, "protocol": proto_label})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_025", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_four_dir(h, "native", conn_a, conn_b, proto_label)
            _run_wire_bind_formats(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_four_dir(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
