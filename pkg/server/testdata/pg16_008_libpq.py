# Copyright 2026 AsterSQL.
"""Task 8 (START-FLOAT-DIGITS): extra_float_digits 1/2/3, no S emitted, 0/-1 0A000, invalid 22023."""
from __future__ import annotations

from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def _assert_float_digits(h: common.Pg16Harness, conn: object, expected: str) -> None:
    # extra_float_digits is NOT a GUC_REPORT parameter: ParameterStatus MUST NOT be emitted.
    assert h.pq.parameter_status(conn, "extra_float_digits") is None, (
        "extra_float_digits must not be reported via ParameterStatus",
        h.pq.parameter_status(conn, "extra_float_digits"),
    )
    assert h.exec_ok(conn, "SHOW extra_float_digits")["rows_text"] == [[expected]]
    assert h.exec_ok(conn, "SELECT current_setting('extra_float_digits')")[
        "rows_text"
    ] == [[expected]]


def _assert_shortest_floats(h: common.Pg16Harness, conn: object) -> None:
    f4 = h.exec_ok(conn, "SELECT 0.1::float4 AS v")["rows_text"][0][0]
    f8 = h.exec_ok(conn, "SELECT 0.1::float8 AS v")["rows_text"][0][0]
    assert f4 == "0.1", ("float4 shortest text mismatch", f4)
    assert f8 == "0.1", ("float8 shortest text mismatch", f8)
    f4_pi = h.exec_ok(conn, "SELECT 3.1415927::float4 AS v")["rows_text"][0][0]
    f8_pi = h.exec_ok(conn, "SELECT 3.141592653589793::float8 AS v")["rows_text"][0][0]
    assert f4_pi == "3.1415927", f4_pi
    assert f8_pi == "3.141592653589793", f8_pi


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_008", port, database) as h:
        pq = h.pq

        # Baseline connection B stays at default 1.
        conn_b = h.open_native(extra_params={"application_name": "pg16_008_b"})
        _assert_float_digits(h, conn_b, "1")
        _assert_shortest_floats(h, conn_b)

        # 1. Raw wire startup for 1, 2, 3 across 3.0 & 3.2: verify NO 'S' for extra_float_digits.
        for ver_label, ver in [
            ("3.0", common.PROTOCOL_VERSION_30),
            ("3.2", common.PROTOCOL_VERSION_32),
        ]:
            for val in ("1", "2", "3"):
                with h.raw_native() as wire:
                    wire.send_startup(
                        ver,
                        [
                            ("user", "root"),
                            ("database", database),
                            ("extra_float_digits", val),
                        ],
                    )
                    init = wire.read_until_ready()
                    assert init and init[-1] == (b"Z", b"I"), (ver_label, val, init)
                    for tag, body in init:
                        if tag == b"S":
                            assert not body.startswith(b"extra_float_digits\x00"), (
                                "unexpected S for extra_float_digits at startup",
                                ver_label,
                                val,
                            )
                    wire.send_msg(b"Q", b"SHOW extra_float_digits\x00")
                    qmsgs = wire.read_until_ready()
                    rows = [
                        common.parse_data_row(body)
                        for tag, body in qmsgs
                        if tag == b"D"
                    ]
                    assert rows == [[val.encode("ascii")]], (ver_label, val, rows)
                    wire.send_msg(b"X", b"")
                    h.record({"case": f"startup_{ver_label}_efd_{val}", "ok": True})

        # 2. Real libpq default 1, SET 1/2/3, SHOW/current_setting, RESET, shortest float4/float8.
        conn_a = h.open_native(extra_params={"application_name": "pg16_008_a"})
        _assert_float_digits(h, conn_a, "1")

        for val in ("2", "3", "1"):
            h.exec_cmd(conn_a, f"SET extra_float_digits = {val}")
            _assert_float_digits(h, conn_a, val)
            _assert_shortest_floats(h, conn_a)
            # B stays isolated at 1.
            _assert_float_digits(h, conn_b, "1")

        # Verify SET/RESET emit NO 'S' on the wire.
        with h.raw_native() as wire:
            wire.send_startup(
                common.PROTOCOL_VERSION_32, [("user", "root"), ("database", database)]
            )
            assert wire.read_until_ready()[-1] == (b"Z", b"I")
            for sql in (b"SET extra_float_digits = 3\x00", b"RESET extra_float_digits\x00"):
                wire.send_msg(b"Q", sql)
                msgs = wire.read_until_ready()
                assert msgs[-1] == (b"Z", b"I")
                for tag, body in msgs:
                    if tag == b"S":
                        assert not body.startswith(b"extra_float_digits\x00"), (
                            "unexpected S after SET/RESET extra_float_digits"
                        )
            wire.send_msg(b"X", b"")

        h.exec_cmd(conn_a, "SET extra_float_digits = 3")
        _assert_float_digits(h, conn_a, "3")
        h.exec_cmd(conn_a, "RESET extra_float_digits")
        _assert_float_digits(h, conn_a, "1")

        # 3. Capability reject: 0 and -1 -> SQLSTATE 0A000 (and startup reject without K/Z).
        for cap_val in ("0", "-1"):
            with h.raw_native() as wire:
                wire.send_startup(
                    common.PROTOCOL_VERSION_32,
                    [
                        ("user", "root"),
                        ("database", database),
                        ("extra_float_digits", cap_val),
                    ],
                )
                msgs = wire.read_until_ready()
                tags = [t.decode("latin1") for t, _ in msgs]
                assert "K" not in tags and "Z" not in tags, (cap_val, tags)
                assert "E" in tags, (cap_val, tags)

            err = h.exec_err(
                conn_a,
                f"SET extra_float_digits = {cap_val}",
                expected_sqlstates="0A000",
            )
            h.record({"case": f"cap_reject_{cap_val}", "sqlstate": err["errors"]["C"]})
            _assert_float_digits(h, conn_a, "1")

        # 4. Non-integer and out-of-range values -> SQLSTATE 22023 (and startup reject without K/Z).
        invalid_cases = [
            ("non_int_str", "'abc'", "abc"),
            ("non_int_float", "'1.5'", "1.5"),
            ("out_of_range_high", "4", "4"),
            ("out_of_range_low", "-16", "-16"),
            ("out_of_range_huge", "999", "999"),
        ]
        for label, sql_lit, raw_val in invalid_cases:
            with h.raw_native() as wire:
                wire.send_startup(
                    common.PROTOCOL_VERSION_32,
                    [
                        ("user", "root"),
                        ("database", database),
                        ("extra_float_digits", raw_val),
                    ],
                )
                msgs = wire.read_until_ready()
                tags = [t.decode("latin1") for t, _ in msgs]
                assert "K" not in tags and "Z" not in tags, (label, tags)
                assert "E" in tags, (label, tags)

            err = h.exec_err(
                conn_a,
                f"SET extra_float_digits = {sql_lit}",
                expected_sqlstates="22023",
            )
            h.record({"case": f"invalid_{label}", "sqlstate": err["errors"]["C"]})
            _assert_float_digits(h, conn_a, "1")

        # Optional PG18 reference check.
        ref = h.open_reference()
        if ref is not None:
            _assert_float_digits(h, ref, "1")
            _assert_shortest_floats(h, ref)
            h.close_conn(ref)

        # Final B verification.
        _assert_float_digits(h, conn_b, "1")
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_008_libpq: START-FLOAT-DIGITS verified", flush=True)


if __name__ == "__main__":
    main()
