# Copyright 2026 AsterSQL.
"""Task 16 (QUERY-PHASE): Phased extended errors (Parse syntax/type, Bind value, Execute PK) skip until Sync."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_016"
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


def _assert_s0(h: Pg16Harness, conn_b) -> None:
    snap = h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"]
    assert snap == [["1", "10"], ["2", "20"]], snap


def _run_phase_round(h: Pg16Harness, w: RawPgWire, conn_b, proto_label: str, round_name: str) -> None:
    # Start explicit txn and perform a valid UPDATE prefix flushed before error
    w.send_msg(b"Q", b"BEGIN\x00")
    assert _drain_ready(w)[-1] == ("Z", b"T")

    _send_built(w, b"P", w.build_parse("", f"UPDATE {TABLE} SET v = 11 WHERE id = 1", []))
    _send_built(w, b"B", w.build_bind("", "", [], [], []))
    _send_built(w, b"E", w.build_execute("", 0))
    w.send_msg(b"H", b"")
    prefix = [_read_msg(w) for _ in range(3)]
    assert [t for t, _ in prefix] == ["1", "2", "C"], (round_name, prefix)

    # Trigger the target phase error
    skipped_stmt = f"s_skip_{round_name}"
    skipped_portal = f"p_skip_{round_name}"
    if round_name == "parse_syntax":
        _send_built(w, b"P", w.build_parse("s_bad_syn", "SELECT FROM", []))
        expected_pre_tags: list[str] = []
    elif round_name == "parse_type":
        _send_built(w, b"P", w.build_parse("s_bad_type", "SELECT 1::wire_query_missing_type_016", []))
        expected_pre_tags = []
    elif round_name == "bind_value":
        _send_built(w, b"P", w.build_parse("s_typed", f"SELECT id FROM {TABLE} WHERE id = $1", [23]))
        _send_built(w, b"B", w.build_bind("p_bad_val", "s_typed", [0], [b"bad"], [0]))
        expected_pre_tags = ["1"]
    elif round_name == "exec_pk":
        _send_built(w, b"P", w.build_parse("s_pk", f"INSERT INTO {TABLE} VALUES (1, 99)", []))
        _send_built(w, b"B", w.build_bind("p_pk", "s_pk", [], [], []))
        _send_built(w, b"E", w.build_execute("p_pk", 0))
        expected_pre_tags = ["1", "2"]
    else:
        raise ValueError(round_name)

    # Pipeline trailing commands that MUST ALL BE SKIPPED until Sync
    _send_built(w, b"P", w.build_parse(skipped_stmt, f"INSERT INTO {TABLE} VALUES (3, 30)", []))
    _send_built(w, b"B", w.build_bind(skipped_portal, skipped_stmt, [], [], []))
    _send_built(w, b"E", w.build_execute(skipped_portal, 0))
    w.send_msg(b"Q", f"DELETE FROM {TABLE}\x00".encode())
    _send_built(w, b"C", w.build_close("S", skipped_stmt))
    w.send_msg(b"H", b"")
    w.send_msg(b"S", b"")

    msgs = _drain_ready(w)
    tags = [t for t, _ in msgs]
    assert tags == expected_pre_tags + ["E", "Z"], (proto_label, round_name, tags)
    assert msgs[-1][1] == b"E", (round_name, msgs[-1])
    err_fields = w.parse_error_fields(next(b for t, b in msgs if t == "E"))
    if round_name == "exec_pk":
        assert err_fields.get("C") == "23505", err_fields

    # B must still observe S0 (uncommitted UPDATE invisible, skipped INSERT/DELETE never ran)
    _assert_s0(h, conn_b)

    # Describe skipped statement in a new Sync round -> must fail (unknown statement or 25P02), still E
    _send_built(w, b"D", w.build_describe("S", skipped_stmt))
    w.send_msg(b"S", b"")
    desc_msgs = _drain_ready(w)
    assert [t for t, _ in desc_msgs] == ["E", "Z"], (round_name, desc_msgs)
    assert desc_msgs[-1][1] == b"E"
    desc_err = w.parse_error_fields(desc_msgs[0][1])
    assert desc_err.get("C") in ("26000", "25P02"), desc_err

    # Simple query in failed txn still fails with 25P02 and Z(E)
    w.send_msg(b"Q", b"SELECT 1\x00")
    q_msgs = _drain_ready(w)
    assert [t for t, _ in q_msgs] == ["E", "Z"], q_msgs
    assert q_msgs[-1][1] == b"E"
    assert w.parse_error_fields(q_msgs[0][1]).get("C") == "25P02"

    # ROLLBACK restores Idle, B and A both see S0, new SELECT 1 succeeds
    w.send_msg(b"Q", b"ROLLBACK\x00")
    rb_msgs = _drain_ready(w)
    assert rb_msgs[-1] == ("Z", b"I"), rb_msgs

    _assert_s0(h, conn_b)
    w.send_msg(b"Q", b"SELECT 1\x00")
    rec_msgs = _drain_ready(w)
    assert [t for t, _ in rec_msgs] == ["T", "D", "C", "Z"], rec_msgs
    assert rec_msgs[-1][1] == b"I"

    # Clean up typed/pk prepared statements if created in this round
    for sname in ("s_typed", "s_pk"):
        _send_built(w, b"C", w.build_close("S", sname))
    w.send_msg(b"S", b"")
    _drain_ready(w)

    h.record(
        {
            "case": f"phase_{round_name}",
            "side": "native_wire",
            "protocol": proto_label,
            "tags": tags,
            "sqlstate": err_fields.get("C"),
            "desc_skipped_sqlstate": desc_err.get("C"),
            "b_s0_preserved": True,
            "recovered": True,
        }
    )


def _run_libpq_check(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    h.exec_cmd(conn_a, "BEGIN")
    h.exec_cmd(conn_a, f"UPDATE {TABLE} SET v = 11 WHERE id = 1")
    err = h.exec_err(conn_a, f"INSERT INTO {TABLE} VALUES (1, 99)", expected_sqlstates=["23505"])
    assert h.pq.transaction_status(conn_a) == 3
    _assert_s0(h, conn_b)
    h.exec_cmd(conn_a, "ROLLBACK")
    assert h.pq.transaction_status(conn_a) == 0
    _assert_s0(h, conn_a)
    h.record(
        {
            "case": "phase_libpq_txn_recovery",
            "side": side,
            "protocol": proto_label,
            "sqlstate": err.get("sqlstate") or err.get("errors", {}).get("C"),
            "recovered": True,
        }
    )


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_016", port, database) as h:
        conn_cleanup = h.open_native(database=database)
        try:
            for proto_label, proto_int in PROTOCOLS:
                extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
                conn_a = h.open_native(database=database, extra_params=extra)
                conn_b = h.open_native(database=database, extra_params=extra)
                _run_libpq_check(h, "native", conn_a, conn_b, proto_label)

                w = _open_raw(h, database, proto_int)
                try:
                    for round_name in ("parse_syntax", "bind_value", "exec_pk", "parse_type"):
                        _seed_table(h, conn_b)
                        _run_phase_round(h, w, conn_b, proto_label, round_name)
                finally:
                    _close_raw(w)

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
