# Copyright 2026 AsterSQL.
"""Task 17 (QUERY-IMPLICIT-PIPELINE): No-BEGIN two-segment pipeline rollback/commit semantics and 2 Sync -> 2 Z(I)."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_017"
PROTOCOLS = (("3.0", 0x00030000), ("3.2", 0x00030002))


def _tag(t) -> str:
    return t.decode("ascii") if isinstance(t, (bytes, bytearray)) else str(t)


def _send_built(w: RawPgWire, tag: bytes, payload: bytes) -> None:
    if len(payload) >= 5 and payload[:1] == tag and struct.unpack("!I", payload[1:5])[0] == len(payload) - 1:
        w.send_msg(tag, payload[5:])
    else:
        w.send_msg(tag, payload)


def _drain_ready(w: RawPgWire) -> list[tuple[str, bytes]]:
    raw = w.read_until_ready()
    msgs = raw[0] if isinstance(raw, tuple) and len(raw) == 2 and isinstance(raw[0], list) else list(raw)
    return [(_tag(t), b) for t, b in msgs]


def _read_msg(w: RawPgWire) -> tuple[str, bytes]:
    t, b = w.read_msg()
    return _tag(t), b


def _close_raw(w: RawPgWire | None) -> None:
    if w is None:
        return
    try:
        w.send_msg(b"X", b"")
    except Exception:
        pass
    close = getattr(w, "close", None)
    if callable(close):
        try:
            close()
            return
        except Exception:
            pass
    sock = getattr(w, "sock", None)
    if sock is not None:
        try:
            sock.close()
        except Exception:
            pass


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


def _snap_equals(rows, expected_pairs: list[tuple[str, str]]) -> bool:
    plain = [[a, b] for a, b in expected_pairs]
    hexed = [[a.encode().hex(), b.encode().hex()] for a, b in expected_pairs]
    return rows == plain or rows == hexed


def _run_wire_pipeline(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    w = _open_raw(h, database, proto_int)
    try:
        # --- Case 1: Two-segment pipeline with failure in segment 1 ---
        # Prefix UPDATE without BEGIN, Flush only (no Sync yet)
        _send_built(w, b"P", w.build_parse("s_upd1", f"UPDATE {TABLE} SET v = 11 WHERE id = 1", []))
        _send_built(w, b"B", w.build_bind("p_upd1", "s_upd1", [], [], []))
        _send_built(w, b"E", w.build_execute("p_upd1", 0))
        w.send_msg(b"H", b"")

        prefix = [_read_msg(w) for _ in range(3)]
        assert [t for t, _ in prefix] == ["1", "2", "C"], (proto_label, prefix)
        assert prefix[2][1].rstrip(b"\x00") == b"UPDATE 1"

        # Before Sync, B MUST NOT see uncommitted UPDATE (must remain S0)
        snap_before_sync = h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows"]
        assert _snap_equals(snap_before_sync, [("1", "10"), ("2", "20")]), snap_before_sync

        # Pipeline rest of segment 1 (dup key error + skipped INSERT id=3 + Sync) AND segment 2 (SELECT 1 + Sync)
        _send_built(w, b"P", w.build_parse("s_dup", f"INSERT INTO {TABLE} VALUES (1, 99)", []))
        _send_built(w, b"B", w.build_bind("p_dup", "s_dup", [], [], []))
        _send_built(w, b"E", w.build_execute("p_dup", 0))
        _send_built(w, b"P", w.build_parse("s_ins3", f"INSERT INTO {TABLE} VALUES (3, 30)", []))
        _send_built(w, b"B", w.build_bind("p_ins3", "s_ins3", [], [], []))
        _send_built(w, b"E", w.build_execute("p_ins3", 0))
        w.send_msg(b"S", b"")

        _send_built(w, b"P", w.build_parse("s_ok2", "SELECT 1", []))
        _send_built(w, b"B", w.build_bind("p_ok2", "s_ok2", [], [], []))
        _send_built(w, b"D", w.build_describe("P", "p_ok2"))
        _send_built(w, b"E", w.build_execute("p_ok2", 0))
        w.send_msg(b"S", b"")

        seg1 = _drain_ready(w)
        seg2 = _drain_ready(w)

        seg1_tags = [t for t, _ in seg1]
        assert seg1_tags == ["1", "2", "E", "Z"], (proto_label, seg1_tags)
        assert seg1[-1][1] == b"I"
        seg1_err = w.parse_error_fields(seg1[2][1])
        assert seg1_err.get("C") == "23505", seg1_err

        seg2_tags = [t for t, _ in seg2]
        assert seg2_tags == ["1", "2", "T", "D", "C", "Z"], (proto_label, seg2_tags)
        assert seg2[-1][1] == b"I"
        assert w.parse_data_row(seg2[3][1]) == [b"1"]

        # Both A and B must see S0 (segment 1 prefix rolled back, id=3 skipped)
        snap_b_after_fail = h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows"]
        assert _snap_equals(snap_b_after_fail, [("1", "10"), ("2", "20")]), snap_b_after_fail

        w.send_msg(b"Q", f"SELECT id, v FROM {TABLE} ORDER BY id\x00".encode())
        a_msgs = _drain_ready(w)
        a_rows = [[c.decode() for c in w.parse_data_row(b)] for t, b in a_msgs if t == "D"]
        assert a_rows == [["1", "10"], ["2", "20"]], a_rows

        h.record(
            {
                "case": "implicit_pipeline_fail_and_seg2",
                "side": "native_wire",
                "protocol": proto_label,
                "seg1_tags": seg1_tags,
                "seg1_sqlstate": seg1_err.get("C"),
                "seg2_tags": seg2_tags,
                "z_count": 2,
                "b_s0_preserved": True,
            }
        )

        # --- Case 2: Implicit segment succeeds and commits ONLY on Sync ---
        _send_built(w, b"P", w.build_parse("s_commit", f"UPDATE {TABLE} SET v = 12 WHERE id = 1", []))
        _send_built(w, b"B", w.build_bind("p_commit", "s_commit", [], [], []))
        _send_built(w, b"E", w.build_execute("p_commit", 0))
        w.send_msg(b"H", b"")

        pref2 = [_read_msg(w) for _ in range(3)]
        assert [t for t, _ in pref2] == ["1", "2", "C"], pref2

        # Before Sync, B must still see S0
        snap_mid = h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows"]
        assert _snap_equals(snap_mid, [("1", "10"), ("2", "20")]), snap_mid

        w.send_msg(b"S", b"")
        sync2 = _drain_ready(w)
        assert sync2 == [("Z", b"I")], sync2

        # After Sync, B observes committed update (1, 12)
        snap_committed = h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows"]
        assert _snap_equals(snap_committed, [("1", "12"), ("2", "20")]), snap_committed

        h.record(
            {
                "case": "implicit_pipeline_commit_on_sync",
                "side": "native_wire",
                "protocol": proto_label,
                "visible_before_sync": False,
                "visible_after_sync": True,
            }
        )
    finally:
        _close_raw(w)


def _run_libpq_baseline(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    res = h.exec_cmd(conn_a, f"UPDATE {TABLE} SET v = 11 WHERE id = 1")
    assert res["command"] == "UPDATE 1"
    snap_b = h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows"]
    assert _snap_equals(snap_b, [("1", "11"), ("2", "20")]), snap_b
    h.record({"case": "implicit_libpq_autocommit_baseline", "side": side, "protocol": proto_label})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_017", port, database) as h:
        conn_cleanup = h.open_native(database=database)
        try:
            for proto_label, proto_int in PROTOCOLS:
                extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
                conn_a = h.open_native(database=database, extra_params=extra)
                conn_b = h.open_native(database=database, extra_params=extra)
                _run_libpq_baseline(h, "native", conn_a, conn_b, proto_label)
                _run_wire_pipeline(h, database, conn_b, proto_label, proto_int)

                ref_a = h.open_reference(extra_params=extra)
                if ref_a is not None:
                    ref_b = h.open_reference(extra_params=extra)
                    _run_libpq_baseline(h, "reference", ref_a, ref_b, proto_label)
                    h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")
        finally:
            try:
                if h.pq.transaction_status(conn_cleanup) in (2, 3):
                    h.exec_cmd(conn_cleanup, "ROLLBACK")
                h.exec_cmd(conn_cleanup, f"DROP TABLE IF EXISTS {TABLE}")
            except Exception:
                pass


if __name__ == "__main__":
    main()
