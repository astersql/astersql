# Copyright 2026 AsterSQL.
"""Task 28 (BINARY-ROWDESC): RowDescription exact fields, physical origin vs expression 0, format/typlen/typmod invariance."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_binary_probe_028"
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
    h.exec_cmd(
        conn,
        f"CREATE TABLE {TABLE} (id integer PRIMARY KEY, label varchar(16), amount numeric(10, 2), v text)",
    )
    h.exec_cmd(conn, f"INSERT INTO {TABLE} VALUES (1, 'alpha', 12.34, 'one')")


def _expected_wire_row_desc_len(fields: list[dict]) -> int:
    # 2 bytes column count + sum(len(utf8(name)) + 1 NUL + 18 fixed bytes)
    return 2 + sum(len(f["name"].encode("utf-8")) + 1 + 18 for f in fields)


def _assert_fields_contract(fields: list[dict], expected_formats: list[int]) -> None:
    assert len(fields) == 6, fields
    names = [f["name"] for f in fields]
    assert names == ["id", "label", "amount", "v", "id_plus", "lit_col"], names

    # Physical columns 0..3 have positive table OID and matching attnum 1..4
    for idx in range(4):
        assert fields[idx]["table"] > 0, (idx, fields[idx])
        assert fields[idx]["attribute"] == idx + 1, (idx, fields[idx])
    table_oid = fields[0]["table"]
    assert all(fields[idx]["table"] == table_oid for idx in range(4)), fields

    # Computed expressions 4..5 have table=0 and attribute=0
    for idx in (4, 5):
        assert fields[idx]["table"] == 0, (idx, fields[idx])
        assert fields[idx]["attribute"] == 0, (idx, fields[idx])

    # Exact type OIDs, typlen (size), typmod (mod), and format codes
    assert [f["oid"] for f in fields] == [23, 1043, 1700, 25, 23, 25], fields
    assert [f["size"] for f in fields] == [4, -1, -1, -1, 4, -1], fields
    assert fields[0]["mod"] == -1, fields[0]
    assert fields[1]["mod"] == 20, fields[1]  # varchar(16) -> 16 + 4
    assert fields[2]["mod"] == ((10 << 16) | 2) + 4, fields[2]  # numeric(10, 2)
    assert fields[3]["mod"] == -1, fields[3]
    assert fields[4]["mod"] == -1, fields[4]
    assert fields[5]["mod"] == -1, fields[5]
    assert [f["format"] for f in fields] == expected_formats, fields


def _run_wire_rowdesc(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    sql = f"SELECT id, label, amount, v, id + 1 AS id_plus, 'lit'::text AS lit_col FROM {TABLE} ORDER BY id"
    with _open_raw(h, database, proto_int) as w:
        try:
            # Statement Describe: format MUST be 0 for all columns
            w.send_msg(b"P", w.build_parse("s_rd", sql, []))
            w.send_msg(b"D", w.build_describe("S", "s_rd"))
            w.send_msg(b"S", b"")
            m_stmt = _drain_ready(w)
            assert [t for t, _ in m_stmt] == ["1", "t", "T", "Z"], m_stmt
            stmt_body = m_stmt[2][1]
            stmt_fields = w.parse_row_desc(stmt_body)
            assert len(stmt_body) == _expected_wire_row_desc_len(stmt_fields), (
                len(stmt_body),
                _expected_wire_row_desc_len(stmt_fields),
            )
            _assert_fields_contract(stmt_fields, [0, 0, 0, 0, 0, 0])

            # Portal Describe with mixed result formats: format follows Bind; typlen/typmod/origin unchanged
            mixed_fmts = [1, 0, 0, 1, 1, 0]
            w.send_msg(b"B", w.build_bind("p_rd", "s_rd", [], [], mixed_fmts))
            w.send_msg(b"D", w.build_describe("P", "p_rd"))
            w.send_msg(b"E", w.build_execute("p_rd", 0))
            w.send_msg(b"S", b"")
            m_port = _drain_ready(w)
            assert [t for t, _ in m_port] == ["2", "T", "D", "C", "Z"], m_port
            port_body = m_port[1][1]
            port_fields = w.parse_row_desc(port_body)
            assert len(port_body) == _expected_wire_row_desc_len(port_fields)
            _assert_fields_contract(port_fields, mixed_fmts)

            # Verify every non-format attribute is strictly identical between statement and portal RowDescription
            for sf, pf in zip(stmt_fields, port_fields):
                for key in ("name", "table", "attribute", "oid", "size", "mod"):
                    assert sf[key] == pf[key], (key, sf, pf)

            row = w.parse_data_row(m_port[2][1])
            assert row == [
                struct.pack("!i", 1),
                b"alpha",
                b"12.34",
                b"one",
                struct.pack("!i", 2),
                b"lit",
            ], row

            assert h.exec_ok(conn_b, f"SELECT id FROM {TABLE}")["rows_text"] == [["1"]]

            h.record(
                {
                    "case": "binary_rowdesc_exact_fields",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "stmt_fields": stmt_fields,
                    "portal_formats": mixed_fmts,
                    "stmt_wire_len": len(stmt_body),
                    "portal_wire_len": len(port_body),
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_rowdesc(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    sql = f"SELECT id, label, amount, v, id + 1 AS id_plus, 'lit'::text AS lit_col FROM {TABLE} ORDER BY id"
    prep = observe(h.pq, h.pq.prepare(conn_a, "s_rd_028", sql, []))
    assert prep["status"] == 1, prep
    desc = observe(h.pq, h.pq.describe_prepared(conn_a, "s_rd_028"))
    assert desc["status"] == 1, desc
    _assert_fields_contract(desc["fields"], [0, 0, 0, 0, 0, 0])

    # Execute with binary result_format=1 (if numeric binary is open) or text=0 and check metadata invariance
    txt = observe(h.pq, h.pq.exec_prepared(conn_a, "s_rd_028", [], None, [], 0))
    assert txt["status"] == 2, txt
    _assert_fields_contract(txt["fields"], [0, 0, 0, 0, 0, 0])

    assert h.exec_ok(conn_b, f"SELECT id FROM {TABLE}")["rows_text"] == [["1"]]
    h.record({"case": "binary_rowdesc_libpq", "side": side, "protocol": proto_label, "fields": desc["fields"]})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_028", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_rowdesc(h, "native", conn_a, conn_b, proto_label)
            _run_wire_rowdesc(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_rowdesc(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
