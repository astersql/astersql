# Copyright 2026 AsterSQL.
"""Task 6 (START-DATESTYLE): DateStyle ISO MDY/DMY/YMD startup, SHOW/SET/RESET, S, date parsing proof."""
from __future__ import annotations

from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def _extract_s(msgs: list[tuple[bytes, bytes]], key: str) -> list[str]:
    prefix = key.encode("utf-8") + b"\x00"
    return [
        body[len(prefix) :].rstrip(b"\x00").decode("utf-8", errors="replace")
        for tag, body in msgs
        if tag == b"S" and body.startswith(prefix)
    ]


def _assert_datestyle(h: common.Pg16Harness, conn: object, expected: str) -> None:
    assert h.pq.parameter_status(conn, "DateStyle") == expected, (
        "PQparameterStatus(DateStyle) mismatch",
        h.pq.parameter_status(conn, "DateStyle"),
        expected,
    )
    assert h.exec_ok(conn, "SHOW DateStyle")["rows_text"] == [[expected]]
    assert h.exec_ok(conn, "SELECT current_setting('DateStyle')")["rows_text"] == [
        [expected]
    ]


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_006", port, database) as h:
        pq = h.pq

        # Baseline connection B stays on default ISO, MDY.
        conn_b = h.open_native(extra_params={"application_name": "pg16_006_b"})
        _assert_datestyle(h, conn_b, "ISO, MDY")
        assert h.exec_ok(conn_b, "SELECT '01/02/2024'::date")["rows_text"] == [
            ["2024-01-02"]
        ]

        # 1. Raw wire startup with ISO, MDY / ISO, DMY / ISO, YMD / ISO across 3.0 & 3.2.
        startup_cases = [
            ("ISO, MDY", "ISO, MDY", "SELECT '01/02/2024'::date", b"2024-01-02"),
            ("ISO, DMY", "ISO, DMY", "SELECT '01/02/2024'::date", b"2024-02-01"),
            ("ISO, YMD", "ISO, YMD", "SELECT '2024/01/02'::date", b"2024-01-02"),
            ("ISO", "ISO, MDY", "SELECT '01/02/2024'::date", b"2024-01-02"),
        ]
        for ver_label, ver in [
            ("3.0", common.PROTOCOL_VERSION_30),
            ("3.2", common.PROTOCOL_VERSION_32),
        ]:
            for raw_in, expected_style, test_sql, expected_date in startup_cases:
                with h.raw_native() as wire:
                    wire.send_startup(
                        ver,
                        [
                            ("user", "root"),
                            ("database", database),
                            ("DateStyle", raw_in),
                        ],
                    )
                    init = wire.read_until_ready()
                    assert init and init[-1] == (b"Z", b"I"), (ver_label, raw_in, init)
                    assert _extract_s(init, "DateStyle") == [expected_style], (
                        ver_label,
                        raw_in,
                        _extract_s(init, "DateStyle"),
                    )
                    wire.send_msg(b"Q", test_sql.encode("utf-8") + b"\x00")
                    qmsgs = wire.read_until_ready()
                    rows = [
                        common.parse_data_row(body)
                        for tag, body in qmsgs
                        if tag == b"D"
                    ]
                    assert rows == [[expected_date]], (ver_label, raw_in, rows)
                    wire.send_msg(b"X", b"")
                    h.record(
                        {
                            "case": f"startup_{ver_label}_{raw_in}",
                            "datestyle": expected_style,
                            "parsed_date": expected_date.decode("ascii"),
                        }
                    )

        # 2. Real libpq SHOW / SET / RESET + S + codec proof.
        conn_a = h.open_native(extra_params={"application_name": "pg16_006_a"})
        _assert_datestyle(h, conn_a, "ISO, MDY")
        assert h.exec_ok(conn_a, "SELECT '01/02/2024'::date")["rows_text"] == [
            ["2024-01-02"]
        ]

        # Switch to ISO, DMY -> 01/02/2024 means Feb 1.
        h.exec_cmd(conn_a, "SET DateStyle = 'ISO, DMY'")
        _assert_datestyle(h, conn_a, "ISO, DMY")
        assert h.exec_ok(conn_a, "SELECT '01/02/2024'::date")["rows_text"] == [
            ["2024-02-01"]
        ]
        # Verify B is completely isolated.
        _assert_datestyle(h, conn_b, "ISO, MDY")
        assert h.exec_ok(conn_b, "SELECT '01/02/2024'::date")["rows_text"] == [
            ["2024-01-02"]
        ]

        # Switch to ISO, YMD.
        h.exec_cmd(conn_a, "SET DateStyle = 'ISO, YMD'")
        _assert_datestyle(h, conn_a, "ISO, YMD")
        assert h.exec_ok(conn_a, "SELECT '2024/01/02'::date")["rows_text"] == [
            ["2024-01-02"]
        ]

        # RESET DateStyle restores ISO, MDY and emits S.
        h.exec_cmd(conn_a, "RESET DateStyle")
        _assert_datestyle(h, conn_a, "ISO, MDY")
        assert h.exec_ok(conn_a, "SELECT '01/02/2024'::date")["rows_text"] == [
            ["2024-01-02"]
        ]

        # 3. Unsupported output styles (SQL, DMY / Postgres, MDY) rejected at startup & SET.
        for bad_style in ("SQL, DMY", "Postgres, MDY", "German", "BOGUS_DATE_STYLE"):
            with h.raw_native() as wire:
                wire.send_startup(
                    common.PROTOCOL_VERSION_32,
                    [
                        ("user", "root"),
                        ("database", database),
                        ("DateStyle", bad_style),
                    ],
                )
                msgs = wire.read_until_ready()
                tags = [t.decode("latin1") for t, _ in msgs]
                assert "K" not in tags and "Z" not in tags, (bad_style, tags)
                assert "E" in tags, (bad_style, tags)
                h.record({"case": f"startup_reject_{bad_style}", "tags": tags})

            err = h.exec_err(
                conn_a,
                f"SET DateStyle = '{bad_style}'",
                expected_sqlstates=("0A000", "22023"),
            )
            h.record(
                {
                    "case": f"set_reject_{bad_style}",
                    "sqlstate": err["errors"]["C"],
                }
            )
            # Original DateStyle must remain unchanged after failed SET.
            _assert_datestyle(h, conn_a, "ISO, MDY")

        # Optional PG18 reference comparison for ISO, DMY parsing.
        ref = h.open_reference()
        if ref is not None:
            h.exec_cmd(ref, "SET DateStyle = 'ISO, DMY'")
            assert h.exec_ok(ref, "SELECT '01/02/2024'::date")["rows_text"] == [
                ["2024-02-01"]
            ]
            h.exec_cmd(ref, "RESET DateStyle")
            h.close_conn(ref)

        # Final B baseline verification.
        _assert_datestyle(h, conn_b, "ISO, MDY")
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_006_libpq: START-DATESTYLE verified", flush=True)


if __name__ == "__main__":
    main()
