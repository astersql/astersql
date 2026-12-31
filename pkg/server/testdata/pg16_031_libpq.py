# Copyright 2026 AsterSQL.
"""Task 31 (BINARY-ENCODE): Controlled encode failure before DataRow/CommandComplete; explicit txn with RETURNING & ROLLBACK."""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_binary_probe_031"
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


def _run_wire_encode_failure(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    with _open_raw(h, database, proto_int) as w:
        try:
            # 1. Read-only controlled result failure (binary result format on division-by-zero / failing projection)
            # Describe succeeds first ('t', 'T'), then Execute fails BEFORE emitting a DataRow or CommandComplete!
            w.send_msg(b"P", w.build_parse("s_enc_ro", f"SELECT id, (100 / (id - 1))::int4 AS q FROM {TABLE} WHERE id = 1", []))
            w.send_msg(b"D", w.build_describe("S", "s_enc_ro"))
            w.send_msg(b"B", w.build_bind("p_enc_ro", "s_enc_ro", [], [], [1, 1]))
            w.send_msg(b"D", w.build_describe("P", "p_enc_ro"))
            w.send_msg(b"E", w.build_execute("p_enc_ro", 0))
            w.send_msg(b"S", b"")
            ro_msgs = _drain_ready(w)
            ro_tags = [t for t, _ in ro_msgs]
            assert ro_msgs[-1] == ("Z", b"I"), ro_msgs
            assert "E" in ro_tags, ro_tags
            assert "D" not in ro_tags, ("must fail before DataRow", ro_tags)
            assert "C" not in ro_tags, ("must fail before CommandComplete", ro_tags)
            ro_err = w.parse_error_fields(next(b for t, b in ro_msgs if t == "E"))

            # 2. Explicit transaction with prior real side-effect + RETURNING failure -> E, ROLLBACK restores S0
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            # Real side-effect inside explicit txn
            w.send_msg(b"Q", f"UPDATE {TABLE} SET v = 11 WHERE id = 1\x00".encode())
            upd_m = _drain_ready(w)
            assert upd_m[-1] == ("Z", b"T") and upd_m[0][1].rstrip(b"\x00") == b"UPDATE 1", upd_m
            # B still sees S0 (uncommitted)
            _assert_s0(h, conn_b)

            # Controlled failure on write statement WITH RETURNING in binary result format
            ret_sql = f"UPDATE {TABLE} SET v = 22 WHERE id = 2 RETURNING id, (100 / (id - 2))::int4 AS q"
            w.send_msg(b"P", w.build_parse("s_ret_fail", ret_sql, []))
            w.send_msg(b"B", w.build_bind("p_ret_fail", "s_ret_fail", [], [], [1, 1]))
            w.send_msg(b"D", w.build_describe("P", "p_ret_fail"))
            w.send_msg(b"E", w.build_execute("p_ret_fail", 0))
            w.send_msg(b"S", b"")
            ret_msgs = _drain_ready(w)
            ret_tags = [t for t, _ in ret_msgs]
            assert "E" in ret_tags, ret_tags
            assert "D" not in ret_tags, ("failing RETURNING must emit no DataRow", ret_tags)
            assert "C" not in ret_tags, ("failing RETURNING must emit no CommandComplete", ret_tags)
            assert ret_msgs[-1] == ("Z", b"E"), ("explicit txn must remain in E until ROLLBACK", ret_msgs)
            ret_err = w.parse_error_fields(next(b for t, b in ret_msgs if t == "E"))

            # Subsequent statement before ROLLBACK is blocked with 25P02
            w.send_msg(b"Q", b"SELECT 1\x00")
            blk = _drain_ready(w)
            assert [t for t, _ in blk] == ["E", "Z"] and blk[-1][1] == b"E"
            assert w.parse_error_fields(blk[0][1]).get("C") == "25P02"

            # B still sees S0 while A is in E
            _assert_s0(h, conn_b)

            # ROLLBACK cleans up the explicit txn; both A and B confirm S0 and A recovers
            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            _assert_s0(h, conn_b)
            w.send_msg(b"Q", f"SELECT id, v FROM {TABLE} ORDER BY id\x00".encode())
            a_after = [[c.decode() for c in w.parse_data_row(b)] for t, b in _drain_ready(w) if t == "D"]
            assert a_after == [["1", "10"], ["2", "20"]], a_after

            h.record(
                {
                    "case": "binary_encode_failure_and_txn_side_effect",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "ro_tags": ro_tags,
                    "ro_sqlstate": ro_err.get("C"),
                    "returning_tags": ret_tags,
                    "returning_sqlstate": ret_err.get("C"),
                    "b_confirmed_rollback": True,
                    "recovered": True,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_encode_failure(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)

    # Read-only failure in binary result format via libpq exec_params
    ro = observe(
        h.pq,
        h.pq.exec_params(
            conn_a,
            f"SELECT id, (100 / (id - 1))::int4 FROM {TABLE} WHERE id = 1",
            [],
            [],
            None,
            [],
            1,
        ),
    )
    assert ro["status"] == 7, ro
    assert h.pq.transaction_status(conn_a) == 0

    # Explicit txn with real UPDATE + failing RETURNING in binary format -> E -> ROLLBACK -> S0
    h.exec_cmd(conn_a, "BEGIN")
    h.exec_cmd(conn_a, f"UPDATE {TABLE} SET v = 11 WHERE id = 1")
    _assert_s0(h, conn_b)

    ret = observe(
        h.pq,
        h.pq.exec_params(
            conn_a,
            f"UPDATE {TABLE} SET v = 22 WHERE id = 2 RETURNING id, (100 / (id - 2))::int4",
            [],
            [],
            None,
            [],
            1,
        ),
    )
    assert ret["status"] == 7, ret
    assert h.pq.transaction_status(conn_a) == 3  # PQTRANS_INERROR
    _assert_s0(h, conn_b)

    h.exec_cmd(conn_a, "ROLLBACK")
    assert h.pq.transaction_status(conn_a) == 0
    _assert_s0(h, conn_a)
    _assert_s0(h, conn_b)

    h.record(
        {
            "case": "binary_encode_libpq_returning_rollback",
            "side": side,
            "protocol": proto_label,
            "ro_sqlstate": ro["errors"]["C"],
            "returning_sqlstate": ret["errors"]["C"],
            "b_confirmed_rollback": True,
        }
    )


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_031", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_encode_failure(h, "native", conn_a, conn_b, proto_label)
            _run_wire_encode_failure(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_encode_failure(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
