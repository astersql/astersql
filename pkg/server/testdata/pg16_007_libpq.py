# Copyright 2026 AsterSQL.
"""Task 7 (START-TIMEZONE): TimeZone UTC vs Asia/Shanghai startup, timestamptz display, SHOW/SET/RESET, S, A/B isolation."""
from __future__ import annotations

from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common

INSTANT_SQL = "SELECT '2024-06-15 12:00:00+00'::timestamptz AS ts"
UTC_DISPLAY = "2024-06-15 12:00:00+00"
SHANGHAI_DISPLAY = "2024-06-15 20:00:00+08"


def _extract_s(msgs: list[tuple[bytes, bytes]], key: str) -> list[str]:
    prefix = key.encode("utf-8") + b"\x00"
    return [
        body[len(prefix) :].rstrip(b"\x00").decode("utf-8", errors="replace")
        for tag, body in msgs
        if tag == b"S" and body.startswith(prefix)
    ]


def _assert_tz(h: common.Pg16Harness, conn: object, expected_tz: str, expected_ts: str) -> None:
    assert h.pq.parameter_status(conn, "TimeZone") == expected_tz, (
        "PQparameterStatus(TimeZone) mismatch",
        h.pq.parameter_status(conn, "TimeZone"),
        expected_tz,
    )
    assert h.exec_ok(conn, "SHOW TimeZone")["rows_text"] == [[expected_tz]]
    assert h.exec_ok(conn, "SELECT current_setting('TimeZone')")["rows_text"] == [
        [expected_tz]
    ]
    ts = h.exec_ok(conn, INSTANT_SQL)["rows_text"][0][0]
    assert ts == expected_ts, (expected_tz, ts, expected_ts)


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_007", port, database) as h:
        pq = h.pq

        # 1. Raw wire startup with TimeZone=UTC and TimeZone=Asia/Shanghai across 3.0 & 3.2.
        for ver_label, ver in [
            ("3.0", common.PROTOCOL_VERSION_30),
            ("3.2", common.PROTOCOL_VERSION_32),
        ]:
            for tz_name, expected_ts in [
                ("UTC", UTC_DISPLAY),
                ("Asia/Shanghai", SHANGHAI_DISPLAY),
            ]:
                with h.raw_native() as wire:
                    wire.send_startup(
                        ver,
                        [
                            ("user", "root"),
                            ("database", database),
                            ("TimeZone", tz_name),
                        ],
                    )
                    init = wire.read_until_ready()
                    assert init and init[-1] == (b"Z", b"I"), (ver_label, tz_name, init)
                    assert _extract_s(init, "TimeZone") == [tz_name], (
                        ver_label,
                        tz_name,
                        _extract_s(init, "TimeZone"),
                    )
                    wire.send_msg(b"Q", INSTANT_SQL.encode("utf-8") + b"\x00")
                    qmsgs = wire.read_until_ready()
                    rows = [
                        common.parse_data_row(body)
                        for tag, body in qmsgs
                        if tag == b"D"
                    ]
                    assert rows == [[expected_ts.encode("utf-8")]], (
                        ver_label,
                        tz_name,
                        rows,
                    )
                    wire.send_msg(b"X", b"")
                    h.record(
                        {
                            "case": f"startup_{ver_label}_{tz_name}",
                            "timezone": tz_name,
                            "rendered": expected_ts,
                        }
                    )

        # 2. Real libpq A/B isolation and SHOW/current_setting/SET/RESET + S.
        conn_a = h.open_native(extra_params={"application_name": "pg16_007_a"})
        conn_b = h.open_native(extra_params={"application_name": "pg16_007_b"})

        h.exec_cmd(conn_a, "SET TimeZone = 'UTC'")
        h.exec_cmd(conn_b, "SET TimeZone = 'Asia/Shanghai'")

        _assert_tz(h, conn_a, "UTC", UTC_DISPLAY)
        _assert_tz(h, conn_b, "Asia/Shanghai", SHANGHAI_DISPLAY)

        # Switch A to Asia/Shanghai, verify B unaffected, then RESET A.
        h.exec_cmd(conn_a, "SET TimeZone = 'Asia/Shanghai'")
        _assert_tz(h, conn_a, "Asia/Shanghai", SHANGHAI_DISPLAY)
        _assert_tz(h, conn_b, "Asia/Shanghai", SHANGHAI_DISPLAY)

        h.exec_cmd(conn_a, "RESET TimeZone")
        reset_tz = pq.parameter_status(conn_a, "TimeZone")
        assert reset_tz is not None
        assert h.exec_ok(conn_a, "SHOW TimeZone")["rows_text"] == [[reset_tz]]
        assert h.exec_ok(conn_a, "SELECT current_setting('TimeZone')")["rows_text"] == [
            [reset_tz]
        ]
        # B remains Asia/Shanghai.
        _assert_tz(h, conn_b, "Asia/Shanghai", SHANGHAI_DISPLAY)

        # 3. Invalid timezone values at startup (raw wire) and via SET (leaves original intact).
        h.exec_cmd(conn_a, "SET TimeZone = 'UTC'")
        _assert_tz(h, conn_a, "UTC", UTC_DISPLAY)

        bad_zones = [
            "Mars/Olympus_Mons",
            "NotAZone/Invalid",
            "UTC'; SELECT 1; --",
        ]
        for bad_tz in bad_zones:
            with h.raw_native() as wire:
                wire.send_startup(
                    common.PROTOCOL_VERSION_32,
                    [
                        ("user", "root"),
                        ("database", database),
                        ("TimeZone", bad_tz),
                    ],
                )
                msgs = wire.read_until_ready()
                tags = [t.decode("latin1") for t, _ in msgs]
                assert "K" not in tags and "Z" not in tags, (bad_tz, tags)
                assert "E" in tags, (bad_tz, tags)
                h.record({"case": f"startup_reject_tz", "tags": tags})

            err = h.exec_err(
                conn_a,
                f"SET TimeZone = '{bad_tz.replace(chr(39), chr(39)*2)}'",
                expected_sqlstates=("22023", "0A000"),
            )
            h.record({"case": "set_reject_tz", "sqlstate": err["errors"]["C"]})
            # Original timezone UTC must remain completely intact.
            _assert_tz(h, conn_a, "UTC", UTC_DISPLAY)

        # Optional PG18 reference check.
        ref = h.open_reference()
        if ref is not None:
            h.exec_cmd(ref, "SET TimeZone = 'UTC'")
            ref_utc = h.exec_ok(ref, INSTANT_SQL)["rows_text"][0][0]
            h.exec_cmd(ref, "SET TimeZone = 'Asia/Shanghai'")
            ref_sh = h.exec_ok(ref, INSTANT_SQL)["rows_text"][0][0]
            assert ref_utc == UTC_DISPLAY and ref_sh == SHANGHAI_DISPLAY, (
                ref_utc,
                ref_sh,
            )
            h.close_conn(ref)

        # Final B check.
        _assert_tz(h, conn_b, "Asia/Shanghai", SHANGHAI_DISPLAY)
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_007_libpq: START-TIMEZONE verified", flush=True)


if __name__ == "__main__":
    main()
