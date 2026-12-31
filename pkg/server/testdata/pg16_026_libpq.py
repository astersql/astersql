# Copyright 2026 AsterSQL.
"""Task 26 (BINARY-FRAME): Bind framing errors within complete L skip writes until Sync; L<4 & half-frame EOF close cleanly."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args

TABLE = "public.wire_binary_probe_026"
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
    h.exec_cmd(conn, f"CREATE TABLE {TABLE} (id integer PRIMARY KEY, v text)")
    h.exec_cmd(conn, f"INSERT INTO {TABLE} VALUES (1, 'one'), (2, 'two')")


def _assert_s0(h: Pg16Harness, conn_b) -> None:
    assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
        ["1", "one"],
        ["2", "two"],
    ]


def _run_recoverable_bind_frame_cases(
    h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int
) -> None:
    _seed_table(h, conn_b)
    with _open_raw(h, database, proto_int) as w:
        try:
            w.send_msg(b"P", w.build_parse("s_frame", f"SELECT id FROM {TABLE} WHERE id = $1", [23]))
            w.send_msg(b"S", b"")
            assert [t for t, _ in _drain_ready(w)] == ["1", "Z"]

            malformed_binds = [
                # 1. Missing NUL terminator
                ("missing_nul", "p_nonul", b"p_nonul_without_terminator"),
                # 2. Parameter length = -2 (invalid negative length other than -1 NULL)
                (
                    "param_len_minus_2",
                    "p_neg2",
                    b"p_neg2\x00s_frame\x00"
                    + struct.pack("!H", 0)
                    + struct.pack("!H", 1)
                    + struct.pack("!i", -2)
                    + struct.pack("!H", 0),
                ),
                # 3. Declared parameter length exceeds remaining bytes in frame
                (
                    "declared_exceeds_remaining",
                    "p_over",
                    b"p_over\x00s_frame\x00"
                    + struct.pack("!H", 0)
                    + struct.pack("!H", 1)
                    + struct.pack("!i", 64)
                    + b"1",
                ),
                # 4. Trailing garbage bytes after complete Bind payload
                (
                    "trailing_bytes",
                    "p_trail",
                    w.build_bind("p_trail", "s_frame", [], [b"1"], []) + b"\xde\xad",
                ),
                # 5. Negative parameter format count (-1 as int16)
                (
                    "negative_count",
                    "p_negcnt",
                    b"p_negcnt\x00s_frame\x00" + struct.pack("!h", -1),
                ),
            ]

            results = {}
            for label, portal_name, raw_body in malformed_binds:
                w.send_msg(b"B", raw_body)
                # Pipeline a side-effecting write that MUST be skipped until Sync
                w.send_msg(b"P", w.build_parse("s_skip", f"INSERT INTO {TABLE} VALUES (99, 'bad')", []))
                w.send_msg(b"B", w.build_bind("p_skip", "s_skip", [], [], []))
                w.send_msg(b"E", w.build_execute("p_skip", 0))
                w.send_msg(b"S", b"")

                msgs = _drain_ready(w)
                assert [t for t, _ in msgs] == ["E", "Z"], (proto_label, label, msgs)
                assert msgs[-1][1] == b"I"
                code = w.parse_error_fields(msgs[0][1]).get("C")
                assert code == "08P01", (label, code)

                # Confirm no partial portal exists
                w.send_msg(b"D", w.build_describe("P", portal_name))
                w.send_msg(b"S", b"")
                probe = _drain_ready(w)
                assert [t for t, _ in probe] == ["E", "Z"], (label, probe)
                assert w.parse_error_fields(probe[0][1]).get("C") == "34000"

                # Confirm B still observes S0 (write was skipped) and connection is recovered
                _assert_s0(h, conn_b)
                w.send_msg(b"Q", b"SELECT 1\x00")
                assert _drain_ready(w)[-1] == ("Z", b"I")
                results[label] = code

            h.record(
                {
                    "case": "binary_frame_recoverable_bind_errors",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "sqlstates": results,
                    "no_partial_portal": True,
                    "writes_skipped": True,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_unrecoverable_frame_cases(
    h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int
) -> None:
    # 1. Outer frame length L < 4 -> server rejects/closes cleanly without scanning for Sync
    with _open_raw(h, database, proto_int) as w:
        w.send_raw(b"B" + struct.pack("!I", 3))
        saw_error = False
        while True:
            msg = w.read_msg()
            if msg is None:
                break
            if msg[0] == b"E":
                saw_error = True
                ef = w.parse_error_fields(msg[1])
                assert ef.get("C") == "08P01", ef
            # Must not emit Z after fatal framing loss
            assert msg[0] != b"Z", msg

    # New connection and B remain completely healthy
    _assert_s0(h, conn_b)
    fresh1 = h.open_native(database=database)
    assert h.exec_ok(fresh1, "SELECT 1")["rows_text"] == [["1"]]
    h.close_conn(fresh1)

    # 2. Half-frame EOF (header claims 64 bytes, only partial payload sent before socket close)
    with _open_raw(h, database, proto_int) as w:
        w.send_raw(b"B" + struct.pack("!I", 64) + b"p_half\x00s_frame")

    _assert_s0(h, conn_b)
    fresh2 = h.open_native(database=database)
    assert h.exec_ok(fresh2, "SELECT 1")["rows_text"] == [["1"]]
    h.close_conn(fresh2)

    h.record(
        {
            "case": "binary_frame_unrecoverable_close",
            "side": "native_wire",
            "protocol": proto_label,
            "l_lt_4_saw_error": saw_error,
            "half_frame_eof_clean": True,
            "fresh_connections_ok": True,
        }
    )


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_026", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _seed_table(h, conn_a)
            assert h.exec_ok(conn_a, "SELECT 1")["rows_text"] == [["1"]]
            _run_recoverable_bind_frame_cases(h, database, conn_b, proto_label, proto_int)
            _run_unrecoverable_frame_cases(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                assert h.exec_ok(ref_a, "SELECT 1")["rows_text"] == [["1"]]
                h.record({"case": "binary_frame_reference_alive", "side": "reference", "protocol": proto_label})


if __name__ == "__main__":
    main()
