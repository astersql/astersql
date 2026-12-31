# Copyright 2026 AsterSQL.
"""Task 27 (BINARY-PARAM): ParameterDescription N/OID by param index ($2, $1, $1), L=6+4N, zero params, portal no t."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_binary_probe_027"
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


def _run_wire_param_desc(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    with _open_raw(h, database, proto_int) as w:
        try:
            # 1. Out-of-order and repeated parameter references: $2, $1, $1 -> N=2 (NOT 3), OIDs=[23, 25], L=6+4*2=14
            sql_idx = f"SELECT $2::text, $1::int4, $1::int4 FROM {TABLE} WHERE id = $1"
            w.send_msg(b"P", w.build_parse("s_idx", sql_idx, [23, 25]))
            w.send_msg(b"D", w.build_describe("S", "s_idx"))
            w.send_msg(b"S", b"")
            m1 = _drain_ready(w)
            assert [t for t, _ in m1] == ["1", "t", "T", "Z"], (proto_label, m1)
            t_body = m1[1][1]
            oids = w.parse_param_desc(t_body)
            assert len(oids) == 2 and oids == [23, 25], oids
            # Wire length L = 4 + len(t_body) == 6 + 4*N
            assert len(t_body) == 2 + 4 * len(oids), (len(t_body), len(oids))
            assert 4 + len(t_body) == 6 + 4 * len(oids)

            # 2. Portal Describe emits NO 't', only 'T'
            w.send_msg(b"B", w.build_bind("p_idx", "s_idx", [1, 0], [struct.pack("!i", 1), b"hello"], [0, 1, 0]))
            w.send_msg(b"D", w.build_describe("P", "p_idx"))
            w.send_msg(b"E", w.build_execute("p_idx", 0))
            w.send_msg(b"S", b"")
            m2 = _drain_ready(w)
            assert [t for t, _ in m2] == ["2", "T", "D", "C", "Z"], m2
            assert "t" not in [t for t, _ in m2]
            row = w.parse_data_row(m2[2][1])
            assert row == [b"hello", struct.pack("!i", 1), b"1"], row

            # 3. Subsequent Binds (text, NULLs) do NOT alter statement ParameterDescription
            w.send_msg(b"B", w.build_bind("", "s_idx", [0, 0], [None, None], [0]))
            w.send_msg(b"E", w.build_execute("", 0))
            w.send_msg(b"D", w.build_describe("S", "s_idx"))
            w.send_msg(b"S", b"")
            m3 = _drain_ready(w)
            assert [t for t, _ in m3] == ["2", "C", "t", "T", "Z"], m3
            t_body_after = m3[2][1]
            oids_after = w.parse_param_desc(t_body_after)
            assert oids_after == [23, 25], oids_after
            assert 4 + len(t_body_after) == 6 + 4 * 2

            # 4. Zero-parameter statement: valid 't' with N=0, L=6, followed by 'T'
            w.send_msg(b"P", w.build_parse("s_zero", f"SELECT id FROM {TABLE} ORDER BY id", []))
            w.send_msg(b"D", w.build_describe("S", "s_zero"))
            w.send_msg(b"S", b"")
            m4 = _drain_ready(w)
            assert [t for t, _ in m4] == ["1", "t", "T", "Z"], m4
            assert w.parse_param_desc(m4[1][1]) == []
            assert 4 + len(m4[1][1]) == 6

            # 5. DML statement: statement Describe -> 't' then 'n' (NoData); portal Describe -> 'n' (no 't')
            w.send_msg(b"P", w.build_parse("s_dml", f"UPDATE {TABLE} SET v = $2 WHERE id = $1", [23, 25]))
            w.send_msg(b"D", w.build_describe("S", "s_dml"))
            w.send_msg(b"B", w.build_bind("", "s_dml", [0, 0], [b"1", b"one"], []))
            w.send_msg(b"D", w.build_describe("P", ""))
            w.send_msg(b"S", b"")
            m5 = _drain_ready(w)
            assert [t for t, _ in m5] == ["1", "t", "n", "2", "n", "Z"], m5
            assert w.parse_param_desc(m5[1][1]) == [23, 25]
            assert 4 + len(m5[1][1]) == 14

            assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
                ["1", "one"],
                ["2", "two"],
            ]

            h.record(
                {
                    "case": "binary_param_desc_indexed",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "indexed_oids": oids,
                    "indexed_frame_len": 4 + len(t_body),
                    "zero_param_frame_len": 4 + len(m4[1][1]),
                    "portal_omits_t": True,
                    "bind_preserves_stmt_param_types": True,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_param_desc(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    sql = f"SELECT $2::text, $1::int4, $1::int4 FROM {TABLE} WHERE id = $1"
    prep = observe(h.pq, h.pq.prepare(conn_a, "s_pdesc_027", sql, [23, 25]))
    assert prep["status"] == 1, prep
    desc = observe(h.pq, h.pq.describe_prepared(conn_a, "s_pdesc_027"))
    assert desc["status"] == 1 and len(desc["fields"]) == 3, desc

    out = observe(h.pq, h.pq.exec_prepared(conn_a, "s_pdesc_027", ["1", "hello"], None, [0, 0], 0))
    assert out["status"] == 2 and out["rows_text"] == [["hello", "1", "1"]], out
    assert len(h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"]) == 2
    h.record({"case": "binary_param_libpq", "side": side, "protocol": proto_label, "rows": out["rows_text"]})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_027", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_param_desc(h, "native", conn_a, conn_b, proto_label)
            _run_wire_param_desc(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_param_desc(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
