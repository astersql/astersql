# Copyright 2026 AsterSQL.
"""Task 4 (START-APPLICATION): application_name startup, SHOW/current_setting, SET/RESET, S, truncation, A/B isolation."""
from __future__ import annotations

from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def _extract_param_status(msgs: list[tuple[bytes, bytes]], key: str) -> list[str]:
    found: list[str] = []
    prefix = key.encode("utf-8") + b"\x00"
    for tag, body in msgs:
        if tag == b"S" and body.startswith(prefix):
            val = body[len(prefix) :].rstrip(b"\x00").decode("utf-8", errors="replace")
            found.append(val)
    return found


def _assert_app_name(h: common.Pg16Harness, conn: object, expected: str) -> None:
    assert h.pq.parameter_status(conn, "application_name") == expected, (
        "PQparameterStatus mismatch",
        h.pq.parameter_status(conn, "application_name"),
        expected,
    )
    shown = h.exec_ok(conn, "SHOW application_name")["rows_text"][0][0]
    assert shown == expected, ("SHOW application_name mismatch", shown, expected)
    cur = h.exec_ok(conn, "SELECT current_setting('application_name')")["rows_text"][0][0]
    assert cur == expected, ("current_setting mismatch", cur, expected)


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_004", port, database) as h:
        pq = h.pq

        # Baseline connection B with distinct application_name.
        conn_b = h.open_native(extra_params={"application_name": "pg16_004_b"})
        _assert_app_name(h, conn_b, "pg16_004_b")

        # 1. Default startup (no application_name) -> empty string.
        conn_def = h.open_native()
        _assert_app_name(h, conn_def, "")
        h.close_conn(conn_def)

        # 2. Startup with application_name across 3.0 & 3.2, SET, and RESET.
        versions = [("default", {})]
        if pq.lib_version() >= 180000:
            versions.extend(
                [
                    ("3.0", {"min_protocol_version": "3.0", "max_protocol_version": "3.0"}),
                    ("3.2", {"min_protocol_version": "3.2", "max_protocol_version": "3.2"}),
                ]
            )
        for vlabel, extra in versions:
            params = dict(extra)
            params["application_name"] = f"pg16_004_{vlabel}"
            conn_a = h.open_native(extra_params=params)
            _assert_app_name(h, conn_a, f"pg16_004_{vlabel}")

            h.exec_cmd(conn_a, "SET application_name = 'pg16_004_changed'")
            _assert_app_name(h, conn_a, "pg16_004_changed")

            # B must remain isolated.
            _assert_app_name(h, conn_b, "pg16_004_b")

            # RESET restores startup/default value consistently across S/SHOW/current_setting.
            h.exec_cmd(conn_a, "RESET application_name")
            reset_val = pq.parameter_status(conn_a, "application_name")
            assert reset_val in (f"pg16_004_{vlabel}", ""), reset_val
            _assert_app_name(h, conn_a, reset_val)
            h.record({"case": f"lifecycle_{vlabel}", "after_reset": reset_val})
            h.close_conn(conn_a)

        # 3. Quotes and semicolons treated strictly as literal value.
        special_val = "app'quote;semi\"val"
        conn_q = h.open_native(extra_params={"application_name": special_val})
        _assert_app_name(h, conn_q, special_val)
        h.exec_cmd(conn_q, "SET application_name = 'set''quote;semi'")
        _assert_app_name(h, conn_q, "set'quote;semi")
        h.close_conn(conn_q)

        # 4. 63-byte truncation (NAMEDATALEN - 1 = 63).
        long_val = "a" * 80
        expected_trunc = "a" * 63
        conn_long = h.open_native(extra_params={"application_name": long_val})
        _assert_app_name(h, conn_long, expected_trunc)
        h.exec_cmd(conn_long, f"SET application_name = '{'b' * 75}'")
        _assert_app_name(h, conn_long, "b" * 63)
        h.close_conn(conn_long)

        # Optional PG18 reference comparison for truncation and RESET.
        ref = h.open_reference(extra_params={"application_name": long_val})
        if ref is not None:
            _assert_app_name(h, ref, expected_trunc)
            h.exec_cmd(ref, "SET application_name = 'ref_mod'")
            _assert_app_name(h, ref, "ref_mod")
            h.exec_cmd(ref, "RESET application_name")
            ref_reset = pq.parameter_status(ref, "application_name")
            h.record({"case": "reference_trunc_reset", "after_reset": ref_reset})
            h.close_conn(ref)

        # 5. Raw wire verification of initial 'S' and changed 'S' on SET and RESET.
        with h.raw_native() as wire:
            wire.send_startup(
                common.PROTOCOL_VERSION_32,
                [
                    ("user", "root"),
                    ("database", database),
                    ("application_name", "wire_init"),
                ],
            )
            init_msgs = wire.read_until_ready()
            assert _extract_param_status(init_msgs, "application_name") == ["wire_init"]

            wire.send_msg(b"Q", b"SET application_name = 'wire_next'\x00")
            set_msgs = wire.read_until_ready()
            assert _extract_param_status(set_msgs, "application_name") == ["wire_next"]

            wire.send_msg(b"Q", b"RESET application_name\x00")
            reset_msgs = wire.read_until_ready()
            reset_s = _extract_param_status(reset_msgs, "application_name")
            assert len(reset_s) == 1 and reset_s[0] in ("wire_init", ""), reset_s
            wire.send_msg(b"X", b"")
            h.record({"case": "raw_wire_s_events", "reset_s": reset_s})

        # Final B isolation check.
        _assert_app_name(h, conn_b, "pg16_004_b")

    print("pg16_004_libpq: START-APPLICATION verified", flush=True)


if __name__ == "__main__":
    main()
