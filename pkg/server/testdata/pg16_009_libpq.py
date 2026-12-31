# Copyright 2026 AsterSQL.
"""Task 9 (START-ISOLATE-SET): SET LOCAL/SESSION tx rollback/commit S notifications, Sync in E, Q & extended paths."""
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


def _assert_setting(h: common.Pg16Harness, conn: object, name: str, expected: str) -> None:
    assert h.pq.parameter_status(conn, name) == expected, (
        name,
        "PQparameterStatus mismatch",
        h.pq.parameter_status(conn, name),
        expected,
    )
    assert h.exec_ok(conn, f"SHOW {name}")["rows_text"] == [[expected]], (
        name,
        expected,
    )


def _exec_ext(h: common.Pg16Harness, conn: object, sql: str) -> dict[str, object]:
    out = common.observe(h.pq, h.pq.exec_params(conn, sql, None, None, None, None, 0))
    assert out["status"] in (common.PGRES_COMMAND_OK, common.PGRES_TUPLES_OK), (sql, out)
    return out


def _run_param_tx_suite(
    h: common.Pg16Harness,
    conn_a: object,
    conn_b: object,
    name: str,
    base_val: str,
    b_val: str,
    local_commit_val: str,
    local_rb_val: str,
    sess_rb_val: str,
    sess_commit_val: str,
    extended: bool,
) -> None:
    run_cmd = _exec_ext if extended else h.exec_cmd
    mode = "extended" if extended else "simple"

    run_cmd(conn_a, f"SET {name} = '{base_val}'")
    _assert_setting(h, conn_a, name, base_val)
    _assert_setting(h, conn_b, name, b_val)

    # 1. BEGIN + SET LOCAL + COMMIT -> restores base_val and emits S.
    run_cmd(conn_a, "BEGIN")
    assert h.pq.transaction_status(conn_a) == common.PQTRANS_INTRANS
    run_cmd(conn_a, f"SET LOCAL {name} = '{local_commit_val}'")
    _assert_setting(h, conn_a, name, local_commit_val)
    _assert_setting(h, conn_b, name, b_val)
    run_cmd(conn_a, "COMMIT")
    assert h.pq.transaction_status(conn_a) == common.PQTRANS_IDLE
    _assert_setting(h, conn_a, name, base_val)
    _assert_setting(h, conn_b, name, b_val)

    # 2. BEGIN + SET LOCAL + ROLLBACK -> restores base_val and emits S.
    run_cmd(conn_a, "BEGIN")
    run_cmd(conn_a, f"SET LOCAL {name} = '{local_rb_val}'")
    _assert_setting(h, conn_a, name, local_rb_val)
    _assert_setting(h, conn_b, name, b_val)
    run_cmd(conn_a, "ROLLBACK")
    assert h.pq.transaction_status(conn_a) == common.PQTRANS_IDLE
    _assert_setting(h, conn_a, name, base_val)
    _assert_setting(h, conn_b, name, b_val)

    # 3. BEGIN + SET SESSION + ROLLBACK -> restores base_val and emits S.
    run_cmd(conn_a, "BEGIN")
    run_cmd(conn_a, f"SET SESSION {name} = '{sess_rb_val}'")
    _assert_setting(h, conn_a, name, sess_rb_val)
    _assert_setting(h, conn_b, name, b_val)
    run_cmd(conn_a, "ROLLBACK")
    assert h.pq.transaction_status(conn_a) == common.PQTRANS_IDLE
    _assert_setting(h, conn_a, name, base_val)
    _assert_setting(h, conn_b, name, b_val)

    # 4. BEGIN + SET SESSION + COMMIT -> persists sess_commit_val, B isolated.
    run_cmd(conn_a, "BEGIN")
    run_cmd(conn_a, f"SET SESSION {name} = '{sess_commit_val}'")
    _assert_setting(h, conn_a, name, sess_commit_val)
    run_cmd(conn_a, "COMMIT")
    assert h.pq.transaction_status(conn_a) == common.PQTRANS_IDLE
    _assert_setting(h, conn_a, name, sess_commit_val)
    _assert_setting(h, conn_b, name, b_val)

    # Restore base_val on A for subsequent checks.
    run_cmd(conn_a, f"SET {name} = '{base_val}'")
    _assert_setting(h, conn_a, name, base_val)
    h.record({"case": f"{name}_{mode}_tx_lifecycle", "ok": True})


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_009", port, database) as h:
        pq = h.pq

        conn_a = h.open_native(extra_params={"application_name": "pg16_009_a"})
        conn_b = h.open_native(extra_params={"application_name": "pg16_009_b"})
        h.exec_cmd(conn_b, "SET TimeZone = 'Asia/Shanghai'")

        # 1. Parameterized suites across Simple Query (Q) and Extended Query for application_name & TimeZone.
        for extended in (False, True):
            _run_param_tx_suite(
                h,
                conn_a,
                conn_b,
                name="application_name",
                base_val="pg16_009_a",
                b_val="pg16_009_b",
                local_commit_val="pg16_009_local_c",
                local_rb_val="pg16_009_local_r",
                sess_rb_val="pg16_009_sess_r",
                sess_commit_val="pg16_009_sess_c",
                extended=extended,
            )
            _run_param_tx_suite(
                h,
                conn_a,
                conn_b,
                name="TimeZone",
                base_val="UTC",
                b_val="Asia/Shanghai",
                local_commit_val="Asia/Tokyo",
                local_rb_val="Europe/London",
                sess_rb_val="America/New_York",
                sess_commit_val="Asia/Shanghai",
                extended=extended,
            )

        # 2. Raw wire proof: Sync does NOT reset values or clear transaction error state 'E';
        #    explicit ROLLBACK restores value and emits 'S'.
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
                        ("application_name", "wire_base"),
                    ],
                )
                assert wire.read_until_ready()[-1] == (b"Z", b"I")

                wire.send_msg(b"Q", b"BEGIN\x00")
                assert wire.read_until_ready()[-1] == (b"Z", b"T")

                wire.send_msg(b"Q", b"SET LOCAL application_name = 'wire_in_tx'\x00")
                set_msgs = wire.read_until_ready()
                assert _extract_s(set_msgs, "application_name") == ["wire_in_tx"]
                assert set_msgs[-1] == (b"Z", b"T")

                # Trigger an error inside the transaction -> enters 'E'.
                wire.send_msg(b"Q", b"SELECT * FROM pg16_009_nonexistent_tbl\x00")
                err_msgs = wire.read_until_ready()
                assert any(t == b"E" for t, _ in err_msgs)
                assert err_msgs[-1] == (b"Z", b"E"), (ver_label, err_msgs[-1])

                # Send Sync ('S') -> MUST stay in 'E' and MUST NOT restore/emit S!
                wire.send_msg(b"S", b"")
                sync_msgs = wire.read_until_ready()
                assert sync_msgs == [(b"Z", b"E")], (ver_label, sync_msgs)
                assert _extract_s(sync_msgs, "application_name") == []

                # Explicit ROLLBACK -> exits 'E' to 'I' and emits 'S' restoring 'wire_base'.
                wire.send_msg(b"Q", b"ROLLBACK\x00")
                rb_msgs = wire.read_until_ready()
                assert rb_msgs[-1] == (b"Z", b"I"), (ver_label, rb_msgs[-1])
                assert _extract_s(rb_msgs, "application_name") == ["wire_base"], (
                    ver_label,
                    _extract_s(rb_msgs, "application_name"),
                )
                wire.send_msg(b"X", b"")
                h.record({"case": f"sync_preserves_E_and_rollback_s_{ver_label}", "ok": True})

        # Optional PG18 reference verification of SET LOCAL + ROLLBACK/COMMIT.
        ref = h.open_reference(extra_params={"application_name": "pg16_009_ref"})
        if ref is not None:
            h.exec_cmd(ref, "BEGIN")
            h.exec_cmd(ref, "SET LOCAL application_name = 'pg16_009_ref_local'")
            _assert_setting(h, ref, "application_name", "pg16_009_ref_local")
            h.exec_cmd(ref, "COMMIT")
            _assert_setting(h, ref, "application_name", "pg16_009_ref")
            h.close_conn(ref)

        # Final B isolation check.
        _assert_setting(h, conn_b, "application_name", "pg16_009_b")
        _assert_setting(h, conn_b, "TimeZone", "Asia/Shanghai")
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_009_libpq: START-ISOLATE-SET verified", flush=True)


if __name__ == "__main__":
    main()
