# Copyright 2026 AsterSQL.
"""Task 18 (QUERY-OLD-ISOLATE): Pre-bound portals blocked in failed txn, B same names unaffected, Terminate without Sync."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_018"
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


def _close_raw(w: RawPgWire | None, send_terminate: bool = True) -> None:
    if w is None:
        return
    if send_terminate:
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


def _assert_s0(h: Pg16Harness, conn_b) -> None:
    snap = h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"]
    assert snap == [["1", "10"], ["2", "20"]], snap


def _run_wire_isolation(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    wa = _open_raw(h, database, proto_int)
    wb = _open_raw(h, database, proto_int)
    wa_term = None
    try:
        # A enters explicit txn and pre-binds read & write portals
        wa.send_msg(b"Q", b"BEGIN\x00")
        assert _drain_ready(wa)[-1] == ("Z", b"T")

        _send_built(wa, b"P", wa.build_parse("s_read", f"SELECT id, v FROM {TABLE} ORDER BY id", []))
        _send_built(wa, b"B", wa.build_bind("p_read", "s_read", [], [], []))
        _send_built(wa, b"P", wa.build_parse("s_write", f"INSERT INTO {TABLE} VALUES (4, 40)", []))
        _send_built(wa, b"B", wa.build_bind("p_write", "s_write", [], [], []))
        wa.send_msg(b"H", b"")
        pre = [_read_msg(wa) for _ in range(4)]
        assert [t for t, _ in pre] == ["1", "2", "1", "2"], pre

        # B uses IDENTICAL statement & portal names concurrently
        _send_built(wb, b"P", wb.build_parse("s_read", f"SELECT id, v FROM {TABLE} ORDER BY id", []))
        _send_built(wb, b"B", wb.build_bind("p_read", "s_read", [], [], []))
        _send_built(wb, b"D", wb.build_describe("P", "p_read"))
        _send_built(wb, b"E", wb.build_execute("p_read", 0))
        wb.send_msg(b"S", b"")
        b_msgs1 = _drain_ready(wb)
        b_rows1 = [[c.decode() for c in wb.parse_data_row(b)] for t, b in b_msgs1 if t == "D"]
        assert b_rows1 == [["1", "10"], ["2", "20"]], b_rows1
        assert b_msgs1[-1] == ("Z", b"I")

        # Trigger duplicate key error on A -> Z(E)
        _send_built(wa, b"P", wa.build_parse("s_err", f"INSERT INTO {TABLE} VALUES (1, 99)", []))
        _send_built(wa, b"B", wa.build_bind("p_err", "s_err", [], [], []))
        _send_built(wa, b"E", wa.build_execute("p_err", 0))
        wa.send_msg(b"S", b"")
        err_msgs = _drain_ready(wa)
        assert err_msgs[-1] == ("Z", b"E"), err_msgs
        assert wa.parse_error_fields(next(b for t, b in err_msgs if t == "E")).get("C") == "23505"

        # Attempt Execute on pre-bound read portal -> MUST fail (25P02 or 34000), NO DataRow, Z(E)
        _send_built(wa, b"E", wa.build_execute("p_read", 0))
        wa.send_msg(b"S", b"")
        read_fail = _drain_ready(wa)
        assert [t for t, _ in read_fail] == ["E", "Z"], (proto_label, read_fail)
        assert read_fail[-1][1] == b"E"
        read_sqlstate = wa.parse_error_fields(read_fail[0][1]).get("C")
        assert read_sqlstate in ("25P02", "34000"), read_sqlstate

        # Attempt Execute on pre-bound write portal -> MUST fail (25P02 or 34000), NO side-effect, Z(E)
        _send_built(wa, b"E", wa.build_execute("p_write", 0))
        wa.send_msg(b"S", b"")
        write_fail = _drain_ready(wa)
        assert [t for t, _ in write_fail] == ["E", "Z"], (proto_label, write_fail)
        assert write_fail[-1][1] == b"E"
        write_sqlstate = wa.parse_error_fields(write_fail[0][1]).get("C")
        assert write_sqlstate in ("25P02", "34000"), write_sqlstate

        # B with same statement/portal names continues working unaffected and sees S0 (no id=4)
        _send_built(wb, b"B", wb.build_bind("p_read", "s_read", [], [], []))
        _send_built(wb, b"E", wb.build_execute("p_read", 0))
        wb.send_msg(b"S", b"")
        b_msgs2 = _drain_ready(wb)
        b_rows2 = [[c.decode() for c in wb.parse_data_row(b)] for t, b in b_msgs2 if t == "D"]
        assert b_rows2 == [["1", "10"], ["2", "20"]], b_rows2
        assert b_msgs2[-1] == ("Z", b"I")

        # ROLLBACK A -> I -> healthy again
        wa.send_msg(b"Q", b"ROLLBACK\x00")
        assert _drain_ready(wa)[-1] == ("Z", b"I")
        wa.send_msg(b"Q", b"SELECT 1\x00")
        assert _drain_ready(wa)[-1] == ("Z", b"I")

        # Separate connection: Terminate while in extended failed state (NO Sync sent)
        wa_term = _open_raw(h, database, proto_int)
        wa_term.send_msg(b"Q", b"BEGIN\x00")
        assert _drain_ready(wa_term)[-1] == ("Z", b"T")
        _send_built(wa_term, b"P", wa_term.build_parse("s_bad", "SELECT FROM", []))
        wa_term.send_msg(b"H", b"")
        t_tag, _ = _read_msg(wa_term)
        assert t_tag == "E", t_tag
        # Send Terminate ('X') directly without Sync -> server closes cleanly without Z
        wa_term.send_msg(b"X", b"")
        _close_raw(wa_term, send_terminate=False)
        wa_term = None

        # B still sees S0 and SELECT 1=1
        _assert_s0(h, conn_b)
        assert len(h.exec_ok(conn_b, "SELECT 1")["rows"]) == 1

        h.record(
            {
                "case": "old_portal_isolation_and_failed_terminate",
                "side": "native_wire",
                "protocol": proto_label,
                "read_portal_sqlstate": read_sqlstate,
                "write_portal_sqlstate": write_sqlstate,
                "b_same_names_ok": True,
                "terminate_without_sync_ok": True,
            }
        )
    finally:
        _close_raw(wa_term)
        _close_raw(wa)
        _close_raw(wb)


def _run_libpq_isolation(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    for conn in (conn_a, conn_b):
        prep = h.pq.prepare(conn, "shared_stmt_018", f"SELECT id, v FROM {TABLE} ORDER BY id", [])
        out = observe(h.pq, prep) if not isinstance(prep, dict) else prep
        assert out["status"] == 1, out

    h.exec_cmd(conn_a, "BEGIN")
    h.exec_err(conn_a, f"INSERT INTO {TABLE} VALUES (1, 99)", expected_sqlstates=["23505"])
    assert h.pq.transaction_status(conn_a) == 3

    # A's prepared statement blocked in failed txn
    a_res = h.pq.exec_prepared(conn_a, "shared_stmt_018", [], None, [], 0)
    a_out = observe(h.pq, a_res)
    assert a_out["status"] == 7, a_out  # PGRES_FATAL_ERROR

    # B's identically named prepared statement works cleanly
    b_res = h.pq.exec_prepared(conn_b, "shared_stmt_018", [], None, [], 0)
    b_out = observe(h.pq, b_res)
    assert b_out["status"] == 2 and b_out["rows_text"] == [["1", "10"], ["2", "20"]], b_out

    h.exec_cmd(conn_a, "ROLLBACK")
    assert h.pq.transaction_status(conn_a) == 0
    h.record({"case": "old_isolate_libpq", "side": side, "protocol": proto_label, "b_unaffected": True})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_018", port, database) as h:
        conn_cleanup = h.open_native(database=database)
        try:
            for proto_label, proto_int in PROTOCOLS:
                extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
                conn_a = h.open_native(database=database, extra_params=extra)
                conn_b = h.open_native(database=database, extra_params=extra)
                _run_libpq_isolation(h, "native", conn_a, conn_b, proto_label)
                _run_wire_isolation(h, database, conn_b, proto_label, proto_int)

                ref_a = h.open_reference(extra_params=extra)
                if ref_a is not None:
                    ref_b = h.open_reference(extra_params=extra)
                    _run_libpq_isolation(h, "reference", ref_a, ref_b, proto_label)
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
