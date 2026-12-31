# Copyright 2026 AsterSQL.
"""Task 19 (QUERY-NAMES-CLOSE): Duplicate named Parse/Bind, unknown/invalid targets, Close cascade & idempotency."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_019"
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


def _run_wire_names_close(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    w = _open_raw(h, database, proto_int)
    try:
        # 1. Duplicate named Parse (42P05) in explicit txn -> no '1', Z(E), ROLLBACK -> I
        w.send_msg(b"Q", b"BEGIN\x00")
        assert _drain_ready(w)[-1] == ("Z", b"T")
        _send_built(w, b"P", w.build_parse("s_dup", f"SELECT id, v FROM {TABLE} ORDER BY id", []))
        w.send_msg(b"S", b"")
        assert [t for t, _ in _drain_ready(w)] == ["1", "Z"]

        _send_built(w, b"P", w.build_parse("s_dup", "SELECT 1", []))
        w.send_msg(b"S", b"")
        dup_p = _drain_ready(w)
        assert [t for t, _ in dup_p] == ["E", "Z"], dup_p
        assert dup_p[-1][1] == b"E"
        dup_p_code = w.parse_error_fields(dup_p[0][1]).get("C")
        assert dup_p_code == "42P05", dup_p_code
        w.send_msg(b"Q", b"ROLLBACK\x00")
        assert _drain_ready(w)[-1] == ("Z", b"I")

        # 2. Duplicate named Bind (42P03) in explicit txn -> no '2', Z(E), ROLLBACK -> I
        w.send_msg(b"Q", b"BEGIN\x00")
        assert _drain_ready(w)[-1] == ("Z", b"T")
        _send_built(w, b"B", w.build_bind("p_dup", "s_dup", [], [], []))
        w.send_msg(b"S", b"")
        assert [t for t, _ in _drain_ready(w)] == ["2", "Z"]

        _send_built(w, b"B", w.build_bind("p_dup", "s_dup", [], [], []))
        w.send_msg(b"S", b"")
        dup_b = _drain_ready(w)
        assert [t for t, _ in dup_b] == ["E", "Z"], dup_b
        assert dup_b[-1][1] == b"E"
        dup_b_code = w.parse_error_fields(dup_b[0][1]).get("C")
        assert dup_b_code == "42P03", dup_b_code
        w.send_msg(b"Q", b"ROLLBACK\x00")
        assert _drain_ready(w)[-1] == ("Z", b"I")

        # 3. Unknown Bind / Describe / Execute and invalid D/C target bytes
        err_cases = [
            ("unknown_bind_stmt", b"B", w.build_bind("p_x", "s_nonexistent", [], [], []), ("26000",)),
            ("unknown_desc_stmt", b"D", w.build_describe("S", "s_nonexistent"), ("26000",)),
            ("unknown_desc_portal", b"D", w.build_describe("P", "p_nonexistent"), ("34000",)),
            ("unknown_exec_portal", b"E", w.build_execute("p_nonexistent", 0), ("34000",)),
            ("invalid_desc_target", b"D", b"X" + b"s_dup\x00", ("08P01",)),
            ("invalid_close_target", b"C", b"X" + b"s_dup\x00", ("08P01",)),
        ]
        observed_codes = {}
        for name, tag, payload, expected_codes in err_cases:
            _send_built(w, tag, payload)
            w.send_msg(b"S", b"")
            msgs = _drain_ready(w)
            assert [t for t, _ in msgs] == ["E", "Z"], (proto_label, name, msgs)
            assert msgs[-1][1] == b"I"
            code = w.parse_error_fields(msgs[0][1]).get("C")
            assert code in expected_codes, (name, code, expected_codes)
            observed_codes[name] = code

        # 4. Close portal keeps statement re-bindable
        w.send_msg(b"Q", b"BEGIN\x00")
        assert _drain_ready(w)[-1] == ("Z", b"T")
        _send_built(w, b"B", w.build_bind("p_keep", "s_dup", [], [], []))
        _send_built(w, b"C", w.build_close("P", "p_keep"))
        _send_built(w, b"B", w.build_bind("p_keep", "s_dup", [], [], []))
        _send_built(w, b"E", w.build_execute("p_keep", 0))
        w.send_msg(b"S", b"")
        keep_msgs = _drain_ready(w)
        assert [t for t, _ in keep_msgs] == ["2", "3", "2", "D", "D", "C", "Z"], keep_msgs
        assert keep_msgs[-1][1] == b"T"

        # 5. Close statement cascades to associated portal
        _send_built(w, b"B", w.build_bind("p_cas", "s_dup", [], [], []))
        _send_built(w, b"C", w.build_close("S", "s_dup"))
        w.send_msg(b"S", b"")
        cas_close = _drain_ready(w)
        assert [t for t, _ in cas_close] == ["2", "3", "Z"], cas_close

        _send_built(w, b"E", w.build_execute("p_cas", 0))
        w.send_msg(b"S", b"")
        cas_exec = _drain_ready(w)
        assert [t for t, _ in cas_exec] == ["E", "Z"], cas_exec
        cas_code = w.parse_error_fields(cas_exec[0][1]).get("C")
        assert cas_code == "34000", cas_code
        w.send_msg(b"Q", b"ROLLBACK\x00")
        assert _drain_ready(w)[-1] == ("Z", b"I")

        # 6. Close missing statement and portal -> succeeds ('3') without breaking pipeline
        _send_built(w, b"C", w.build_close("S", "no_such_stmt_019"))
        _send_built(w, b"C", w.build_close("P", "no_such_portal_019"))
        _send_built(w, b"P", w.build_parse("s_after", "SELECT 1", []))
        _send_built(w, b"B", w.build_bind("p_after", "s_after", [], [], []))
        _send_built(w, b"E", w.build_execute("p_after", 0))
        w.send_msg(b"S", b"")
        miss_msgs = _drain_ready(w)
        assert [t for t, _ in miss_msgs] == ["3", "3", "1", "2", "D", "C", "Z"], miss_msgs
        assert miss_msgs[-1][1] == b"I"
        assert w.parse_data_row(miss_msgs[4][1]) == [b"1"]

        h.record(
            {
                "case": "names_and_close_cascade",
                "side": "native_wire",
                "protocol": proto_label,
                "dup_parse": dup_p_code,
                "dup_bind": dup_b_code,
                "error_codes": observed_codes,
                "cascade_sqlstate": cas_code,
                "missing_close_pipeline_ok": True,
            }
        )
    finally:
        _close_raw(w)


def _run_libpq_check(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    r1 = h.pq.prepare(conn_a, "s_libpq_019", f"SELECT id, v FROM {TABLE} ORDER BY id", [])
    o1 = observe(h.pq, r1) if not isinstance(r1, dict) else r1
    assert o1["status"] == 1, o1

    # Duplicate prepare name rejected with 42P05
    r2 = h.pq.prepare(conn_a, "s_libpq_019", "SELECT 1", [])
    o2 = observe(h.pq, r2) if not isinstance(r2, dict) else r2
    assert o2["status"] == 7, o2
    code = o2.get("sqlstate") or o2.get("errors", {}).get("C")
    assert code == "42P05", o2

    # Original statement still works cleanly; B reads baseline
    re = h.pq.exec_prepared(conn_a, "s_libpq_019", [], None, [], 0)
    oe = observe(h.pq, re)
    assert oe["status"] == 2 and oe["rows_text"] == [["1", "10"], ["2", "20"]], oe
    assert len(h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows"]) == 2

    h.record({"case": "names_libpq_dup_prepare", "side": side, "protocol": proto_label, "sqlstate": code})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_019", port, database) as h:
        conn_cleanup = h.open_native(database=database)
        try:
            for proto_label, proto_int in PROTOCOLS:
                extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
                conn_a = h.open_native(database=database, extra_params=extra)
                conn_b = h.open_native(database=database, extra_params=extra)
                _run_libpq_check(h, "native", conn_a, conn_b, proto_label)
                _run_wire_names_close(h, database, conn_b, proto_label, proto_int)

                ref_a = h.open_reference(extra_params=extra)
                if ref_a is not None:
                    ref_b = h.open_reference(extra_params=extra)
                    _run_libpq_check(h, "reference", ref_a, ref_b, proto_label)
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
