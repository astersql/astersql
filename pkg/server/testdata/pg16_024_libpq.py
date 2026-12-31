# Copyright 2026 AsterSQL.
"""Task 24 (QUERY-CONTROL): Non-empty Flush/Sync body rejected (08P01), Flush preserves failed state, 1:1 Sync/Z count."""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args

TABLE = "public.wire_query_probe_024"
PROTOCOLS = (("3.0", 0x00030000), ("3.2", 0x00030002))


def _tag(t: bytes) -> str:
    return t.decode("ascii")


def _drain_ready(w: RawPgWire) -> list[tuple[str, bytes]]:
    return [(_tag(t), b) for t, b in w.read_until_ready()]


def _read_msg(w: RawPgWire) -> tuple[str, bytes] | None:
    msg = w.read_msg()
    if msg is None:
        return None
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


def _probe_nonempty_control(
    h: Pg16Harness,
    database: str,
    conn_b,
    proto_label: str,
    proto_int: int,
    ctrl_tag: bytes,
    label: str,
) -> None:
    with _open_raw(h, database, proto_int) as w:
        w.send_msg(ctrl_tag, b"extra")
        first = _read_msg(w)
        assert first is not None, (label, "expected ErrorResponse before close or Sync")
        assert first[0] == "E", (label, first)
        ef = w.parse_error_fields(first[1])
        assert ef.get("C") == "08P01", (label, ef)

        # Check whether connection closed (FATAL) or remained sync-recoverable (ERROR)
        closed = False
        try:
            w.send_msg(b"S", b"")
            rest = _drain_ready(w)
            if not any(t == "Z" for t, _ in rest):
                closed = True
            else:
                w.send_msg(b"Q", b"SELECT 1\x00")
                rec = _drain_ready(w)
                assert rec and rec[-1] == ("Z", b"I"), rec
                w.send_msg(b"X", b"")
        except Exception:
            closed = True

    # Connection B and a brand-new connection remain completely healthy
    assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
        ["1", "10"],
        ["2", "20"],
    ]
    fresh = h.open_native(database=database)
    assert h.exec_ok(fresh, "SELECT 1")["rows_text"] == [["1"]]
    h.close_conn(fresh)

    h.record(
        {
            "case": f"control_nonempty_{label}",
            "side": "native_wire",
            "protocol": proto_label,
            "sqlstate": ef.get("C"),
            "severity": ef.get("V") or ef.get("S"),
            "closed_after_error": closed,
            "fresh_conn_healthy": True,
        }
    )


def _run_wire_control(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)

    # 1. Non-empty Flush and Sync bodies rejected with 08P01
    _probe_nonempty_control(h, database, conn_b, proto_label, proto_int, b"H", "flush")
    _probe_nonempty_control(h, database, conn_b, proto_label, proto_int, b"S", "sync")

    # 2. Flush does NOT clear extended failed state; trailing write is still skipped until Sync
    with _open_raw(h, database, proto_int) as w:
        try:
            w.send_msg(b"P", w.build_parse("s_bad", "SELECT FROM", []))
            w.send_msg(b"H", b"")
            err_msg = _read_msg(w)
            assert err_msg is not None and err_msg[0] == "E", err_msg

            # After Flush, send write pipeline + Flush + Sync; write MUST still be skipped!
            w.send_msg(b"P", w.build_parse("s_skip", f"INSERT INTO {TABLE} VALUES (3, 30)", []))
            w.send_msg(b"B", w.build_bind("p_skip", "s_skip", [], [], []))
            w.send_msg(b"E", w.build_execute("p_skip", 0))
            w.send_msg(b"H", b"")
            w.send_msg(b"S", b"")
            after = _drain_ready(w)
            assert after == [("Z", b"I")], (proto_label, after)

            # B confirms id=3 was never inserted
            assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
                ["1", "10"],
                ["2", "20"],
            ]

            # 3. 1:1 Sync/Z count without swallowing the next pipelined segment
            w.send_msg(b"P", w.build_parse("s_bad2", "SELECT FROM", []))
            w.send_msg(b"S", b"")
            w.send_msg(b"P", w.build_parse("s_next", "SELECT 42", []))
            w.send_msg(b"B", w.build_bind("p_next", "s_next", [], [], []))
            w.send_msg(b"E", w.build_execute("p_next", 0))
            w.send_msg(b"S", b"")

            seg1 = _drain_ready(w)
            seg2 = _drain_ready(w)
            assert [t for t, _ in seg1] == ["E", "Z"] and seg1[-1][1] == b"I", seg1
            assert [t for t, _ in seg2] == ["1", "2", "D", "C", "Z"] and seg2[-1][1] == b"I", seg2
            assert w.parse_data_row(seg2[2][1]) == [b"42"]

            h.record(
                {
                    "case": "control_flush_preserves_failed_and_sync_1to1",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "flush_kept_failed": True,
                    "sync_z_pairs": 2,
                    "next_segment_preserved": True,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_024", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _seed_table(h, conn_a)
            assert h.exec_ok(conn_a, "SELECT 1")["rows_text"] == [["1"]]
            _run_wire_control(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                assert h.exec_ok(ref_a, "SELECT 1")["rows_text"] == [["1"]]
                h.record({"case": "control_reference_alive", "side": "reference", "protocol": proto_label})


if __name__ == "__main__":
    main()
