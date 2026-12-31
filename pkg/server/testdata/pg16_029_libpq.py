# Copyright 2026 AsterSQL.
"""Task 29 (BINARY-ROW-NULL-EMPTY): DataRow lengths, NULL=-1, empty=0, zero rows no D, NoData vs zero-row SELECT, codec gate."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_binary_probe_029"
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
    h.exec_cmd(conn, f"CREATE TABLE {TABLE} (id integer PRIMARY KEY, t text, b bytea)")
    h.exec_cmd(conn, f"INSERT INTO {TABLE} VALUES (1, NULL, NULL), (2, '', ''::bytea), (3, 'ok', '\\x0102'::bytea)")


def _inspect_raw_data_row(body: bytes) -> tuple[int, list[tuple[int, bytes]]]:
    """Return (col_count, [(wire_len, payload_bytes), ...]) verifying exact byte consumption."""
    (count,) = struct.unpack_from("!H", body, 0)
    pos = 2
    entries: list[tuple[int, bytes]] = []
    for _ in range(count):
        (ln,) = struct.unpack_from("!i", body, pos)
        pos += 4
        if ln == -1:
            entries.append((-1, b""))
        else:
            assert ln >= 0 and pos + ln <= len(body), (ln, pos, len(body))
            entries.append((ln, body[pos : pos + ln]))
            pos += ln
    assert pos == len(body), (pos, len(body))
    return count, entries


def _run_wire_null_empty(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    with _open_raw(h, database, proto_int) as w:
        try:
            # 1. Mixed NULL / empty / non-empty rows in both text (R=[0]) and binary (R=[1])
            w.send_msg(b"P", w.build_parse("s_rows", f"SELECT id, t, b FROM {TABLE} ORDER BY id", []))
            w.send_msg(b"S", b"")
            assert [t for t, _ in _drain_ready(w)] == ["1", "Z"]

            for rfmt in (0, 1):
                w.send_msg(b"B", w.build_bind("", "s_rows", [], [], [rfmt]))
                w.send_msg(b"D", w.build_describe("P", ""))
                w.send_msg(b"E", w.build_execute("", 0))
                w.send_msg(b"S", b"")
                msgs = _drain_ready(w)
                assert [t for t, _ in msgs] == ["2", "T", "D", "D", "D", "C", "Z"], (rfmt, msgs)
                desc = w.parse_row_desc(msgs[1][1])
                assert len(desc) == 3 and [f["oid"] for f in desc] == [23, 25, 17], desc
                assert [f["format"] for f in desc] == [rfmt, rfmt, rfmt], desc

                # Row 1: (1, NULL, NULL) -> NULL is -1 with 0 payload bytes
                c1, e1 = _inspect_raw_data_row(msgs[2][1])
                assert c1 == 3
                assert e1[0] == ((4, struct.pack("!i", 1)) if rfmt == 1 else (1, b"1")), e1
                assert e1[1] == (-1, b""), e1
                assert e1[2] == (-1, b""), e1

                # Row 2: (2, '', ''::bytea) -> empty is 0 with 0 payload bytes (NOT -1!)
                c2, e2 = _inspect_raw_data_row(msgs[3][1])
                assert c2 == 3
                assert e2[0] == ((4, struct.pack("!i", 2)) if rfmt == 1 else (1, b"2")), e2
                assert e2[1] == (0, b""), e2
                if rfmt == 1:
                    assert e2[2] == (0, b""), e2
                else:
                    # Text format bytea '' is either \x (hex format, len 2) or empty
                    assert e2[2][0] >= 0 and e2[2][0] != -1, e2

                # Row 3: (3, 'ok', \x0102)
                c3, e3 = _inspect_raw_data_row(msgs[4][1])
                assert c3 == 3
                assert e3[0] == ((4, struct.pack("!i", 3)) if rfmt == 1 else (1, b"3")), e3
                assert e3[1] == (2, b"ok"), e3
                if rfmt == 1:
                    assert e3[2] == (2, b"\x01\x02"), e3

            # 2. All-NULL row in both text and binary
            w.send_msg(b"P", w.build_parse("s_allnull", "SELECT NULL::int4, NULL::text, NULL::bytea", []))
            for rfmt in (0, 1):
                w.send_msg(b"B", w.build_bind("", "s_allnull", [], [], [rfmt]))
                w.send_msg(b"D", w.build_describe("P", ""))
                w.send_msg(b"E", w.build_execute("", 0))
                w.send_msg(b"S", b"")
                an = _drain_ready(w)
                expected_tags = ["1", "2", "T", "D", "C", "Z"] if rfmt == 0 else ["2", "T", "D", "C", "Z"]
                assert [t for t, _ in an] == expected_tags, (rfmt, an)
                d_body = next(b for t, b in an if t == "D")
                cnt, entries = _inspect_raw_data_row(d_body)
                assert cnt == 3 and entries == [(-1, b""), (-1, b""), (-1, b"")], entries

            # 3. Zero-row SELECT: stable RowDescription ('T'), NO DataRow ('D'), C(SELECT 0)
            w.send_msg(b"P", w.build_parse("s_zero", f"SELECT id, t, b FROM {TABLE} WHERE id = 999", []))
            w.send_msg(b"B", w.build_bind("", "s_zero", [], [], [1]))
            w.send_msg(b"D", w.build_describe("P", ""))
            w.send_msg(b"E", w.build_execute("", 0))
            w.send_msg(b"S", b"")
            zr = _drain_ready(w)
            assert [t for t, _ in zr] == ["1", "2", "T", "C", "Z"], zr
            z_desc = w.parse_row_desc(zr[2][1])
            assert [f["oid"] for f in z_desc] == [23, 25, 17] and [f["format"] for f in z_desc] == [1, 1, 1]
            assert zr[3][1].rstrip(b"\x00") == b"SELECT 0"

            # 4. NoData ('n') vs zero-row SELECT ('T')
            w.send_msg(b"P", w.build_parse("s_nodata", f"UPDATE {TABLE} SET t = 'x' WHERE id = 999", []))
            w.send_msg(b"B", w.build_bind("", "s_nodata", [], [], []))
            w.send_msg(b"D", w.build_describe("P", ""))
            w.send_msg(b"E", w.build_execute("", 0))
            w.send_msg(b"S", b"")
            nd = _drain_ready(w)
            assert [t for t, _ in nd] == ["1", "2", "n", "C", "Z"], nd
            assert nd[3][1].rstrip(b"\x00") == b"UPDATE 0"

            # 5. All-NULL & zero-row codec gate check on binary format for an exotic/gated type (e.g. inet / point)
            gate_results = {}
            for probe_label, sql_probe in (
                ("all_null_gated_codec", "SELECT NULL::inet"),
                ("zero_row_gated_codec", f"SELECT NULL::inet FROM {TABLE} WHERE id = 999"),
            ):
                w.send_msg(b"P", w.build_parse("s_gate", sql_probe, []))
                w.send_msg(b"B", w.build_bind("", "s_gate", [], [], [1]))
                w.send_msg(b"D", w.build_describe("P", ""))
                w.send_msg(b"E", w.build_execute("", 0))
                w.send_msg(b"S", b"")
                gm = _drain_ready(w)
                assert gm[-1] == ("Z", b"I"), gm
                if any(t == "E" for t, _ in gm):
                    ef = w.parse_error_fields(next(b for t, b in gm if t == "E"))
                    gate_results[probe_label] = {"status": "rejected", "sqlstate": ef.get("C")}
                else:
                    gate_results[probe_label] = {"status": "accepted", "tags": [t for t, _ in gm]}
                w.send_msg(b"C", w.build_close("S", "s_gate"))
                w.send_msg(b"S", b"")
                _drain_ready(w)

            assert len(h.exec_ok(conn_b, f"SELECT id FROM {TABLE} ORDER BY id")["rows_text"]) == 3

            h.record(
                {
                    "case": "binary_row_null_empty_and_gate",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "null_wire_len": -1,
                    "empty_wire_len": 0,
                    "zero_row_no_data_row": True,
                    "nodata_distinct_from_zero_row": True,
                    "codec_gate_probe": gate_results,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_null_empty(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    for rfmt in (0, 1):
        out = observe(h.pq, h.pq.exec_params(conn_a, f"SELECT id, t, b FROM {TABLE} ORDER BY id", [], [], None, [], rfmt))
        assert out["status"] == 2 and len(out["rows"]) == 3, (rfmt, out)
        # Row 0: NULLs
        assert out["rows"][0][1] is None and out["rows"][0][2] is None, out
        # Row 1: empty string is "" (not None)
        assert out["rows"][1][1] == "", out
        if rfmt == 1:
            assert out["rows"][1][2] == "", out

    zero = observe(h.pq, h.pq.exec_params(conn_a, f"SELECT id, t, b FROM {TABLE} WHERE id = 999", [], [], None, [], 1))
    assert zero["status"] == 2 and len(zero["rows"]) == 0 and len(zero["fields"]) == 3, zero
    assert len(h.exec_ok(conn_b, f"SELECT id FROM {TABLE}")["rows_text"]) == 3
    h.record({"case": "binary_row_null_empty_libpq", "side": side, "protocol": proto_label})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_029", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_null_empty(h, "native", conn_a, conn_b, proto_label)
            _run_wire_null_empty(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_null_empty(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
