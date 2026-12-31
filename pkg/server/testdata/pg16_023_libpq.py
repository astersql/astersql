# Copyright 2026 AsterSQL.
"""Task 23 (QUERY-MULTI): Multi-statement simple Q handoff, error rollback of implicit prefix, syntax error executes nothing."""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_023"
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


def _assert_s0(h: Pg16Harness, conn_b) -> None:
    assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
        ["1", "10"],
        ["2", "20"],
    ]


def _run_wire_multi(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    with _open_raw(h, database, proto_int) as w:
        try:
            # 1. UPDATE ...; SELECT ... -> two result sets + single Z(I) (or documented 0A000 before side-effect)
            _seed_table(h, conn_b)
            w.send_msg(
                b"Q",
                f"UPDATE {TABLE} SET v = 11 WHERE id = 1; SELECT id, v FROM {TABLE} ORDER BY id\x00".encode(),
            )
            m1 = _drain_ready(w)
            tags1 = [t for t, _ in m1]
            assert tags1.count("Z") == 1 and m1[-1] == ("Z", b"I"), m1
            if "E" in tags1:
                ef1 = w.parse_error_fields(next(b for t, b in m1 if t == "E"))
                assert ef1.get("C") == "0A000", ef1
                _assert_s0(h, conn_b)
                multi_supported = False
            else:
                assert tags1 == ["C", "T", "D", "D", "C", "Z"], (proto_label, tags1)
                assert m1[0][1].rstrip(b"\x00") == b"UPDATE 1"
                assert m1[4][1].rstrip(b"\x00") == b"SELECT 2"
                rows1 = [[c.decode() for c in w.parse_data_row(b)] for t, b in m1 if t == "D"]
                assert rows1 == [["1", "11"], ["2", "20"]], rows1
                assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
                    ["1", "11"],
                    ["2", "20"],
                ]
                multi_supported = True

            h.record(
                {
                    "case": "multi_update_select",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "multi_supported": multi_supported,
                    "tags": tags1,
                    "z_count": tags1.count("Z"),
                }
            )

            # 2. 2nd statement unique violation stops 3rd statement (DELETE) & rolls back implicit prefix (UPDATE)
            _seed_table(h, conn_b)
            w.send_msg(
                b"Q",
                (
                    f"UPDATE {TABLE} SET v = 11 WHERE id = 1; "
                    f"INSERT INTO {TABLE} VALUES (1, 99); "
                    f"DELETE FROM {TABLE}\x00"
                ).encode(),
            )
            m2 = _drain_ready(w)
            tags2 = [t for t, _ in m2]
            assert tags2.count("Z") == 1 and m2[-1] == ("Z", b"I"), m2
            assert "E" in tags2, m2
            ef2 = w.parse_error_fields(next(b for t, b in m2 if t == "E"))
            if multi_supported:
                assert ef2.get("C") == "23505", ef2
                # DELETE must never complete
                assert not any(t == "C" and b.startswith(b"DELETE") for t, b in m2), m2
            else:
                assert ef2.get("C") == "0A000", ef2
            # Both A and B must still observe S0
            _assert_s0(h, conn_b)
            w.send_msg(b"Q", f"SELECT id, v FROM {TABLE} ORDER BY id\x00".encode())
            a2 = [[c.decode() for c in w.parse_data_row(b)] for t, b in _drain_ready(w) if t == "D"]
            assert a2 == [["1", "10"], ["2", "20"]], a2

            h.record(
                {
                    "case": "multi_second_pk_rollback",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "tags": tags2,
                    "sqlstate": ef2.get("C"),
                    "s0_preserved": True,
                }
            )

            # 3. 2nd statement syntax error executes NOTHING (no C(UPDATE 1), S0 unchanged)
            _seed_table(h, conn_b)
            w.send_msg(
                b"Q",
                f"UPDATE {TABLE} SET v = 11 WHERE id = 1; SELECT FROM\x00".encode(),
            )
            m3 = _drain_ready(w)
            tags3 = [t for t, _ in m3]
            assert tags3 == ["E", "Z"], (proto_label, tags3)
            assert m3[-1] == ("Z", b"I")
            ef3 = w.parse_error_fields(m3[0][1])
            assert ef3.get("C") in ("42601", "0A000"), ef3
            _assert_s0(h, conn_b)

            # Recovery check
            w.send_msg(b"Q", b"SELECT 1\x00")
            rec = _drain_ready(w)
            assert [t for t, _ in rec] == ["T", "D", "C", "Z"], rec
            assert rec[-1] == ("Z", b"I")

            h.record(
                {
                    "case": "multi_second_syntax_no_exec",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "tags": tags3,
                    "sqlstate": ef3.get("C"),
                    "s0_preserved": True,
                    "recovered": True,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_multi(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    sql = f"UPDATE {TABLE} SET v = 11 WHERE id = 1; SELECT id, v FROM {TABLE} ORDER BY id"
    res = observe(h.pq, h.pq.exec_simple(conn_a, sql))
    if res["status"] == 7:
        assert res["errors"]["C"] == "0A000", res
        _assert_s0(h, conn_b)
    else:
        assert res["status"] == 2 and res["rows_text"] == [["1", "11"], ["2", "20"]], res
        assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
            ["1", "11"],
            ["2", "20"],
        ]
    assert h.pq.transaction_status(conn_a) == 0
    assert h.exec_ok(conn_a, "SELECT 1")["rows_text"] == [["1"]]
    h.record(
        {
            "case": "multi_libpq_simple_q",
            "side": side,
            "protocol": proto_label,
            "status": res["status"],
            "sqlstate": res["errors"]["C"] or None,
        }
    )


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_023", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_multi(h, "native", conn_a, conn_b, proto_label)
            _run_wire_multi(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_multi(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
