# Copyright 2026 AsterSQL.
"""Task 13 (START-INJECTION): Startup parameter injection defense, bounded inputs, B/sql_mode intact, no secret leakage."""
from __future__ import annotations

from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def main() -> None:
    port, database = common.main_args()
    canary_tbl = "pg16_013_inj_canary"
    # Synthetic sentinel password used strictly in-memory to verify non-leakage in error diagnostics.
    sentinel_pw = "pg16_013_sentinel_secret_not_leaked"

    with common.Pg16Harness("pg16_013", port, database) as h:
        pq = h.pq

        # Baseline connection B: snapshot settings and create canary table with 0 rows.
        conn_b = h.open_native(extra_params={"application_name": "pg16_013_b"})
        h.exec_cmd(conn_b, f"DROP TABLE IF EXISTS {canary_tbl}")
        h.exec_cmd(conn_b, f"CREATE TABLE {canary_tbl} (id int)")
        h.add_cleanup(f"DROP TABLE IF EXISTS {canary_tbl}")
        b_tz_before = h.exec_ok(conn_b, "SHOW TimeZone")["rows_text"][0][0]
        b_db_before = h.exec_ok(conn_b, "SELECT current_database()")["rows_text"][0][0]
        assert h.exec_ok(conn_b, f"SELECT count(*) FROM {canary_tbl}")["rows_text"] == [
            ["0"]
        ]

        # 1. Quotes/semicolons SQL injection payload in application_name:
        #    must be treated strictly as data (bounded to 63 bytes) or safely rejected, never executed.
        inj_app = f"app'; INSERT INTO {canary_tbl} VALUES (1); --"
        conn_app = h.open_native(extra_params={"application_name": inj_app})
        got_app = h.exec_ok(conn_app, "SHOW application_name")["rows_text"][0][0]
        assert got_app == inj_app[:63], (got_app, inj_app[:63])
        assert pq.parameter_status(conn_app, "application_name") == inj_app[:63]
        h.close_conn(conn_app)
        h.record({"case": "app_name_injection_literal", "len": len(got_app)})

        # 2. Quotes/semicolons SQL injection payload in database name:
        #    must be safely rejected (3D000), NO K/Z, no SQL executed.
        inj_db = f"{database}'; INSERT INTO {canary_tbl} VALUES (2); --"
        h.open_native(database=inj_db, expect_ok=False)
        with h.raw_native() as wire:
            wire.send_startup(
                common.PROTOCOL_VERSION_32, [("user", "root"), ("database", inj_db)]
            )
            msgs = wire.read_until_ready()
            tags = [t.decode("latin1") for t, _ in msgs]
            assert "K" not in tags and "Z" not in tags, tags
            err = next(
                (common.parse_error_fields(body) for tag, body in msgs if tag == b"E"),
                None,
            )
            assert err is not None and err.get("C") == "3D000", err
            h.record({"case": "db_injection_rejected", "sqlstate": err.get("C")})

        # 3. TimeZone injection payloads (quotes, semicolons, newlines):
        #    MUST be rejected at startup (no K/Z) and at runtime SET (leaving TimeZone intact).
        tz_payloads = [
            f"UTC'; INSERT INTO {canary_tbl} VALUES (3); --",
            "UTC'; SET sql_mode = ''; --",
            "UTC\nSET application_name = 'pwned'",
            "UTC; DROP TABLE pg16_013_inj_canary",
        ]
        for idx, tz_bad in enumerate(tz_payloads):
            for ver_label, ver in [
                ("3.0", common.PROTOCOL_VERSION_30),
                ("3.2", common.PROTOCOL_VERSION_32),
            ]:
                with h.raw_native() as wire:
                    wire.send_startup(
                        ver,
                        [
                            ("user", "root"),
                            ("database", database),
                            ("TimeZone", tz_bad),
                        ],
                    )
                    msgs = wire.read_until_ready()
                    tags = [t.decode("latin1") for t, _ in msgs]
                    assert "K" not in tags and "Z" not in tags, (idx, ver_label, tags)
                    assert "E" in tags, (idx, ver_label, tags)
            err = h.exec_err(
                conn_b,
                f"SET TimeZone = '{tz_bad.replace(chr(39), chr(39)*2)}'",
                expected_sqlstates=("22023", "0A000"),
            )
            h.record(
                {"case": f"tz_injection_{idx}_rejected", "sqlstate": err["errors"]["C"]}
            )

        # 4. Overlong and newline inputs are bounded safely.
        nl_app = "line1\nline2\rline3"
        conn_nl = h.open_native(extra_params={"application_name": nl_app})
        got_nl = pq.parameter_status(conn_nl, "application_name")
        assert got_nl is not None and len(got_nl.encode("utf-8")) <= 63
        h.close_conn(conn_nl)

        overlong_app = "z" * 4096
        conn_over = h.open_native(extra_params={"application_name": overlong_app})
        got_over = pq.parameter_status(conn_over, "application_name")
        assert got_over == "z" * 63, (len(got_over or ""),)
        h.close_conn(conn_over)

        # Overlong startup frame (> MAX_STARTUP_LENGTH 10000) rejected cleanly without K/Z.
        with h.raw_native() as wire:
            wire.send_raw(struct.pack("!II", 12000, common.PROTOCOL_VERSION_32))
            msgs = wire.read_until_ready()
            tags = [t.decode("latin1") for t, _ in msgs]
            assert "K" not in tags and "Z" not in tags, tags
            h.record({"case": "overlong_startup_frame_rejected", "tags": tags})

        # 5. Secret non-leakage check: failed auth diagnostics MUST NOT echo the password.
        h.open_native(
            database=database,
            user=f"{database}_secret_probe_user",
            password=sentinel_pw,
            expect_ok=False,
        )
        assert sentinel_pw not in h.last_connect_error, (
            "authentication diagnostic leaked password!"
        )
        h.record({"case": "auth_diagnostic_no_secret_leak", "verified": True})

        # 6. Canary table still has 0 rows and connection B's settings/state are completely intact.
        assert h.exec_ok(conn_b, f"SELECT count(*) FROM {canary_tbl}")["rows_text"] == [
            ["0"]
        ], "startup injection caused unexpected table write!"
        assert pq.parameter_status(conn_b, "application_name") == "pg16_013_b"
        assert h.exec_ok(conn_b, "SHOW TimeZone")["rows_text"] == [[b_tz_before]]
        assert h.exec_ok(conn_b, "SELECT current_database()")["rows_text"] == [
            [b_db_before]
        ]
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_013_libpq: START-INJECTION verified", flush=True)


if __name__ == "__main__":
    main()
