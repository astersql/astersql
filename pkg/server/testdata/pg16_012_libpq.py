# Copyright 2026 AsterSQL.
"""Task 12 (START-INTERRUPT-RECONNECT): Mid-startup disconnects, clean reconnect, stale cancel key invalid, B healthy."""
from __future__ import annotations

from pathlib import Path
import struct
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_012", port, database) as h:
        pq = h.pq

        # Baseline connection B must remain healthy across all startup interrupts and reconnects.
        conn_b = h.open_native(extra_params={"application_name": "pg16_012_b"})
        assert h.exec_ok(conn_b, "SELECT 1 AS alive")["rows_text"] == [["1"]]

        # 1. Abrupt disconnect mid-length word (only 2 of 4 bytes sent).
        with h.raw_native() as wire:
            wire.send_raw(b"\x00\x00")
        h.record({"case": "disconnect_mid_length_word", "closed": True})

        # 2. Abrupt disconnect mid-startup payload (length=40, only 6 bytes of payload sent).
        with h.raw_native() as wire:
            wire.send_raw(struct.pack("!II", 40, common.PROTOCOL_VERSION_32) + b"us")
        h.record({"case": "disconnect_mid_startup_payload", "closed": True})

        # 3. Abrupt disconnect right after SSLRequest refusal before sending StartupMessage.
        with h.raw_native() as wire:
            wire.send_raw(struct.pack("!II", 8, common.SSL_REQUEST_CODE))
            _ = wire.sock.recv(1)
        h.record({"case": "disconnect_after_ssl_probe", "closed": True})

        # 4. Establish a 3.2 raw connection, capture its (pid, secret) in memory only (NEVER log secret),
        #    modify session state, then abruptly drop TCP without Terminate ('X').
        old_pid = 0
        old_secret = b""
        with h.raw_native() as wire:
            wire.send_startup(
                common.PROTOCOL_VERSION_32,
                [
                    ("user", "root"),
                    ("database", database),
                    ("application_name", "pg16_012_dropped"),
                    ("TimeZone", "Asia/Shanghai"),
                ],
            )
            init = wire.read_until_ready()
            assert init and init[-1] == (b"Z", b"I")
            k_body = next(body for tag, body in init if tag == b"K")
            assert len(k_body) == 36
            old_pid = struct.unpack_from("!I", k_body, 0)[0]
            old_secret = k_body[4:]
            wire.send_msg(b"Q", b"BEGIN\x00")
            assert wire.read_until_ready()[-1] == (b"Z", b"T")
            # Drop without Terminate ('X').
        h.record({"case": "abrupt_drop_in_tx", "old_pid": old_pid})

        # Give server a brief moment to observe EOF and release the dropped worker/cancel registration.
        time.sleep(0.1)

        # 5. Reconnect cleanly across 3.0 and 3.2: must rebuild fresh application_name, TimeZone, tx 'I'.
        versions = [("default", {})]
        if pq.lib_version() >= 180000:
            versions.extend(
                [
                    ("3.0", {"min_protocol_version": "3.0", "max_protocol_version": "3.0"}),
                    ("3.2", {"min_protocol_version": "3.2", "max_protocol_version": "3.2"}),
                ]
            )
        reconnected = None
        for vlabel, extra in versions:
            params = dict(extra)
            params["application_name"] = f"pg16_012_reconn_{vlabel}"
            conn_a = h.open_native(extra_params=params)
            assert pq.transaction_status(conn_a) == common.PQTRANS_IDLE
            assert pq.parameter_status(conn_a, "application_name") == f"pg16_012_reconn_{vlabel}"
            assert h.exec_ok(conn_a, "SHOW TimeZone")["rows_text"] == [["UTC"]]
            assert h.exec_ok(conn_a, "SELECT 100")["rows_text"] == [["100"]]
            h.record({"case": f"reconnect_clean_{vlabel}", "pid": pq.backend_pid(conn_a)})
            if reconnected is None:
                reconnected = conn_a
            else:
                h.close_conn(conn_a)

        # 6. Send stale CancelRequest with dropped connection's (old_pid, old_secret):
        #    must be ignored and must NOT affect reconnected connection or B.
        with h.raw_native() as cancel_wire:
            cancel_wire.send_cancel(old_pid, old_secret)
            assert cancel_wire.read_msg() is None
        h.record({"case": "stale_cancel_key_ignored", "old_pid": old_pid})

        assert reconnected is not None
        assert h.exec_ok(reconnected, "SELECT 200")["rows_text"] == [["200"]]
        assert pq.transaction_status(reconnected) == common.PQTRANS_IDLE
        h.close_conn(reconnected)

        # 7. Connection B remained completely healthy throughout.
        assert h.exec_ok(conn_b, "SELECT 300")["rows_text"] == [["300"]]
        assert pq.parameter_status(conn_b, "application_name") == "pg16_012_b"
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_012_libpq: START-INTERRUPT-RECONNECT verified", flush=True)


if __name__ == "__main__":
    main()
