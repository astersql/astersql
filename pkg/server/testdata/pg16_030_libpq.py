# Copyright 2026 AsterSQL.
"""Task 30 (BINARY-METADATA): Two portals & repeated Bind keep fixed description; external DDL triggers invalidation/error."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_binary_probe_030"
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
    h.exec_cmd(conn, f"CREATE TABLE {TABLE} (id integer PRIMARY KEY, v integer NOT NULL)")
    h.exec_cmd(conn, f"INSERT INTO {TABLE} VALUES (1, 10), (2, 20)")


def _run_wire_metadata(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    with _open_raw(h, database, proto_int) as w:
        try:
            # 1. Two portals & repeated Bind keep fixed description
            w.send_msg(b"P", w.build_parse("s_meta", f"SELECT id, v FROM {TABLE} WHERE id = $1", [23]))
            w.send_msg(b"D", w.build_describe("S", "s_meta"))
            w.send_msg(b"S", b"")
            init = _drain_ready(w)
            assert [t for t, _ in init] == ["1", "t", "T", "Z"], init
            orig_desc = w.parse_row_desc(init[2][1])
            assert [f["oid"] for f in orig_desc] == [23, 23], orig_desc
            assert [f["size"] for f in orig_desc] == [4, 4], orig_desc

            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")
            w.send_msg(b"B", w.build_bind("p_m1", "s_meta", [0], [b"1"], [0, 0]))
            w.send_msg(b"B", w.build_bind("p_m2", "s_meta", [1], [struct.pack("!i", 2)], [1, 1]))
            w.send_msg(b"D", w.build_describe("P", "p_m1"))
            w.send_msg(b"E", w.build_execute("p_m1", 0))
            w.send_msg(b"D", w.build_describe("P", "p_m2"))
            w.send_msg(b"E", w.build_execute("p_m2", 0))
            w.send_msg(b"S", b"")
            m_two = _drain_ready(w)
            assert [t for t, _ in m_two] == ["2", "2", "T", "D", "C", "T", "D", "C", "Z"], m_two
            d1 = w.parse_row_desc(m_two[2][1])
            d2 = w.parse_row_desc(m_two[5][1])
            for k in ("name", "table", "attribute", "oid", "size", "mod"):
                assert [f[k] for f in d1] == [f[k] for f in orig_desc], (k, d1, orig_desc)
                assert [f[k] for f in d2] == [f[k] for f in orig_desc], (k, d2, orig_desc)
            assert w.parse_data_row(m_two[3][1]) == [b"1", b"10"]
            assert w.parse_data_row(m_two[6][1]) == [struct.pack("!i", 2), struct.pack("!i", 20)]
            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            # Repeated unnamed Bind changing param values keeps identical description
            for val in (b"1", b"2"):
                w.send_msg(b"B", w.build_bind("", "s_meta", [0], [val], [1, 1]))
                w.send_msg(b"D", w.build_describe("P", ""))
                w.send_msg(b"E", w.build_execute("", 0))
                w.send_msg(b"S", b"")
                rep = _drain_ready(w)
                assert [t for t, _ in rep] == ["2", "T", "D", "C", "Z"], rep
                rd = w.parse_row_desc(rep[1][1])
                assert [f["oid"] for f in rd] == [23, 23] and [f["size"] for f in rd] == [4, 4]

            # 2. External DDL from connection B alters column v from integer (23) to bigint (20)
            h.exec_cmd(conn_b, f"ALTER TABLE {TABLE} ALTER COLUMN v TYPE bigint")

            # Connection A tries to Bind & Execute stale prepared statement s_meta in binary format
            w.send_msg(b"B", w.build_bind("", "s_meta", [0], [b"1"], [1, 1]))
            w.send_msg(b"E", w.build_execute("", 0))
            w.send_msg(b"S", b"")
            after_ddl = _drain_ready(w)
            assert after_ddl[-1] == ("Z", b"I"), after_ddl

            # Must reject cached plan result type change (0A000) rather than silently sending 8-byte int8 under 4-byte int4 description!
            assert any(t == "E" for t, _ in after_ddl), (
                "stale prepared statement silently succeeded after external ALTER COLUMN TYPE",
                after_ddl,
            )
            assert not any(t == "D" for t, _ in after_ddl), after_ddl
            ddl_err = w.parse_error_fields(next(b for t, b in after_ddl if t == "E"))
            ddl_sqlstate = ddl_err.get("C")
            assert ddl_sqlstate in ("0A000", "42804"), ddl_err

            # 3. Recovery: connection A remains usable and a newly prepared statement sees OID 20 (int8, 8 bytes)
            w.send_msg(b"P", w.build_parse("s_meta_new", f"SELECT id, v FROM {TABLE} WHERE id = $1", [23]))
            w.send_msg(b"D", w.build_describe("S", "s_meta_new"))
            w.send_msg(b"B", w.build_bind("", "s_meta_new", [0], [b"1"], [1, 1]))
            w.send_msg(b"E", w.build_execute("", 0))
            w.send_msg(b"S", b"")
            rec = _drain_ready(w)
            assert [t for t, _ in rec] == ["1", "t", "T", "2", "D", "C", "Z"], rec
            new_desc = w.parse_row_desc(rec[2][1])
            assert [f["oid"] for f in new_desc] == [23, 20], new_desc
            assert [f["size"] for f in new_desc] == [4, 8], new_desc
            assert w.parse_data_row(rec[4][1]) == [struct.pack("!i", 1), struct.pack("!q", 10)]

            h.record(
                {
                    "case": "binary_metadata_ddl_invalidation",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "stale_exec_sqlstate": ddl_sqlstate,
                    "new_oids": [f["oid"] for f in new_desc],
                    "new_sizes": [f["size"] for f in new_desc],
                    "recovered": True,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_metadata(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    prep = observe(h.pq, h.pq.prepare(conn_a, "s_meta_030", f"SELECT id, v FROM {TABLE} WHERE id = $1", [23]))
    assert prep["status"] == 1, prep
    d1 = observe(h.pq, h.pq.describe_prepared(conn_a, "s_meta_030"))
    assert d1["status"] == 1 and [f["oid"] for f in d1["fields"]] == [23, 23], d1

    h.exec_cmd(conn_b, f"ALTER TABLE {TABLE} ALTER COLUMN v TYPE bigint")
    stale = observe(h.pq, h.pq.exec_prepared(conn_a, "s_meta_030", ["1"], None, [0], 1))
    assert stale["status"] == 7 and stale["errors"]["C"] == "0A000", stale

    # Recovery via fresh query / prepare
    fresh = observe(h.pq, h.pq.exec_params(conn_a, f"SELECT id, v FROM {TABLE} WHERE id = $1", [23], ["1"], None, [0], 1))
    assert fresh["status"] == 2 and [f["oid"] for f in fresh["fields"]] == [23, 20], fresh
    h.record(
        {
            "case": "binary_metadata_libpq_ddl",
            "side": side,
            "protocol": proto_label,
            "stale_sqlstate": stale["errors"]["C"],
            "recovered_oids": [f["oid"] for f in fresh["fields"]],
        }
    )


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_030", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_metadata(h, "native", conn_a, conn_b, proto_label)
            _run_wire_metadata(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_metadata(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
