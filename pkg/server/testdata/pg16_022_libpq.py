# Copyright 2026 AsterSQL.
"""Task 22 (QUERY-PAGE-EFFECT): Execute maxRows paging, PortalSuspended, exhausted retry, single DML side-effect, isolated portals."""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_022"
PROTOCOLS = (("3.0", 0x00030000), ("3.2", 0x00030002))


def _tag(t: bytes) -> str:
    return t.decode("ascii")


def _drain_ready(w: RawPgWire) -> list[tuple[str, bytes]]:
    return [(_tag(t), b) for t, b in w.read_until_ready()]


def _read_msg(w: RawPgWire) -> tuple[str, bytes]:
    msg = w.read_msg()
    assert msg is not None, "unexpected EOF"
    return _tag(msg[0]), msg[1]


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


def _run_wire_page_effect(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    with _open_raw(h, database, proto_int) as w:
        try:
            # 1. Paging maxRows=1, then maxRows=0, then exhausted retry -> SELECT 0
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"P", w.build_parse("s_sel", f"SELECT id, v FROM {TABLE} ORDER BY id", []))
            w.send_msg(b"B", w.build_bind("p_sel", "s_sel", [], [], []))
            w.send_msg(b"E", w.build_execute("p_sel", 1))
            w.send_msg(b"H", b"")
            step1 = [_read_msg(w) for _ in range(4)]
            assert [t for t, _ in step1] == ["1", "2", "D", "s"], step1
            assert w.parse_data_row(step1[2][1]) == [b"1", b"10"]

            w.send_msg(b"E", w.build_execute("p_sel", 0))
            w.send_msg(b"H", b"")
            step2 = [_read_msg(w) for _ in range(2)]
            assert [t for t, _ in step2] == ["D", "C"], step2
            assert w.parse_data_row(step2[0][1]) == [b"2", b"20"]
            step2_tag = step2[1][1].rstrip(b"\x00").decode()
            assert step2_tag in ("SELECT 1", "SELECT 2"), step2_tag

            # Exhausted portal retry returns SELECT 0 with NO old rows
            w.send_msg(b"E", w.build_execute("p_sel", 0))
            w.send_msg(b"S", b"")
            step3 = _drain_ready(w)
            assert [t for t, _ in step3] == ["C", "Z"], step3
            assert step3[0][1].rstrip(b"\x00") == b"SELECT 0", step3[0]
            assert step3[-1][1] == b"T"

            # 2. Boundary with 3 rows and maxRows=2 -> 2 rows + s, then 1 row + C
            w.send_msg(b"Q", f"INSERT INTO {TABLE} VALUES (3, 30)\x00".encode())
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"B", w.build_bind("p_3row", "s_sel", [], [], []))
            w.send_msg(b"E", w.build_execute("p_3row", 2))
            w.send_msg(b"H", b"")
            p3_a = [_read_msg(w) for _ in range(4)]
            assert [t for t, _ in p3_a] == ["2", "D", "D", "s"], p3_a
            assert w.parse_data_row(p3_a[1][1]) == [b"1", b"10"]
            assert w.parse_data_row(p3_a[2][1]) == [b"2", b"20"]

            w.send_msg(b"E", w.build_execute("p_3row", 2))
            w.send_msg(b"S", b"")
            p3_b = _drain_ready(w)
            assert [t for t, _ in p3_b] == ["D", "C", "Z"], p3_b
            assert w.parse_data_row(p3_b[0][1]) == [b"3", b"30"]

            # 3. Isolated cache & offset across two portals bound to the same statement
            w.send_msg(b"B", w.build_bind("p_iso1", "s_sel", [], [], []))
            w.send_msg(b"B", w.build_bind("p_iso2", "s_sel", [], [], []))
            w.send_msg(b"E", w.build_execute("p_iso1", 1))
            w.send_msg(b"E", w.build_execute("p_iso2", 2))
            w.send_msg(b"E", w.build_execute("p_iso1", 1))
            w.send_msg(b"S", b"")
            iso_msgs = _drain_ready(w)
            assert [t for t, _ in iso_msgs] == ["2", "2", "D", "s", "D", "D", "s", "D", "s", "Z"], iso_msgs
            assert w.parse_data_row(iso_msgs[2][1]) == [b"1", b"10"]  # p_iso1 row 1
            assert w.parse_data_row(iso_msgs[4][1]) == [b"1", b"10"]  # p_iso2 row 1
            assert w.parse_data_row(iso_msgs[5][1]) == [b"2", b"20"]  # p_iso2 row 2
            assert w.parse_data_row(iso_msgs[7][1]) == [b"2", b"20"]  # p_iso1 row 2 (unpolluted)

            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            # 4. UPDATE v = v + 1 repeated Execute runs side-effect ONCE (v=11, NOT 12)
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"P", w.build_parse("s_upd", f"UPDATE {TABLE} SET v = v + 1 WHERE id = 1", []))
            w.send_msg(b"B", w.build_bind("p_upd", "s_upd", [], [], []))
            w.send_msg(b"E", w.build_execute("p_upd", 1))
            w.send_msg(b"E", w.build_execute("p_upd", 0))
            w.send_msg(b"S", b"")
            upd_msgs = _drain_ready(w)
            assert [t for t, _ in upd_msgs] == ["1", "2", "C", "C", "Z"], upd_msgs
            assert upd_msgs[2][1].rstrip(b"\x00") == b"UPDATE 1", upd_msgs[2]
            assert upd_msgs[-1][1] == b"T"

            # Verify inside A that v is 11 (not 12), and B still sees 10
            w.send_msg(b"Q", f"SELECT v FROM {TABLE} WHERE id = 1\x00".encode())
            check_a = _drain_ready(w)
            a_val = [w.parse_data_row(b)[0].decode() for t, b in check_a if t == "D"]
            assert a_val == ["11"], a_val
            assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
                ["1", "10"],
                ["2", "20"],
            ]

            # ROLLBACK restores both A and B to S0
            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")
            w.send_msg(b"Q", f"SELECT id, v FROM {TABLE} ORDER BY id\x00".encode())
            final_a = [[c.decode() for c in w.parse_data_row(b)] for t, b in _drain_ready(w) if t == "D"]
            assert final_a == [["1", "10"], ["2", "20"]], final_a
            assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
                ["1", "10"],
                ["2", "20"],
            ]

            h.record(
                {
                    "case": "page_and_single_side_effect",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "step2_tag": step2_tag,
                    "exhausted_tag": "SELECT 0",
                    "portal_isolation_ok": True,
                    "update_value_after_double_execute": a_val[0],
                    "rollback_restored_s0": True,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_effect(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    h.exec_cmd(conn_a, "BEGIN")
    upd = h.exec_cmd(conn_a, f"UPDATE {TABLE} SET v = v + 1 WHERE id = 1")
    assert upd["command"] == "UPDATE 1", upd
    assert h.exec_ok(conn_a, f"SELECT v FROM {TABLE} WHERE id = 1")["rows_text"] == [["11"]]
    assert h.exec_ok(conn_b, f"SELECT v FROM {TABLE} WHERE id = 1")["rows_text"] == [["10"]]
    h.exec_cmd(conn_a, "ROLLBACK")
    assert h.exec_ok(conn_a, f"SELECT v FROM {TABLE} WHERE id = 1")["rows_text"] == [["10"]]
    h.record({"case": "page_effect_libpq_txn", "side": side, "protocol": proto_label})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_022", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_effect(h, "native", conn_a, conn_b, proto_label)
            _run_wire_page_effect(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_effect(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
