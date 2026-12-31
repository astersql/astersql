# Copyright 2026 AsterSQL.
"""Task 10 (START-REPLICATION): replication startup gating, false/off/no/0 pass, invalid reject, clean reconnect."""
from __future__ import annotations

from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_010", port, database) as h:
        pq = h.pq

        # Baseline connection B remains healthy throughout.
        conn_b = h.open_native(extra_params={"application_name": "pg16_010_b"})
        assert h.exec_ok(conn_b, "SELECT 1")["rows_text"] == [["1"]]

        # 1. Replication mode values MUST be rejected with NO K and NO Z (both libpq and raw wire 3.0/3.2).
        reject_vals = ["true", "on", "yes", "1", "database", "TRUE", "DATABASE"]
        for val in reject_vals:
            h.open_native(extra_params={"replication": val}, expect_ok=False)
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
                            ("replication", val),
                        ],
                    )
                    msgs = wire.read_until_ready()
                    tags = [t.decode("latin1") for t, _ in msgs]
                    assert "K" not in tags and "Z" not in tags, (val, ver_label, tags)
                    assert "E" in tags, (val, ver_label, tags)
                    err = next(
                        common.parse_error_fields(body)
                        for tag, body in msgs
                        if tag == b"E"
                    )
                    h.record(
                        {
                            "case": f"reject_repl_{val}_{ver_label}",
                            "tags": tags,
                            "sqlstate": err.get("C"),
                        }
                    )

        # 2. Non-replication values (false/off/no/0) MUST complete normal auth and SQL execution.
        allow_vals = ["false", "off", "no", "0"]
        for val in allow_vals:
            conn = h.open_native(extra_params={"replication": val})
            assert h.exec_ok(conn, "SELECT 1 AS ok")["rows_text"] == [["1"]]
            assert pq.transaction_status(conn) == common.PQTRANS_IDLE
            h.close_conn(conn)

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
                            ("replication", val),
                        ],
                    )
                    msgs = wire.read_until_ready()
                    tags = [t.decode("latin1") for t, _ in msgs]
                    assert "K" in tags and "Z" in tags, (val, ver_label, tags)
                    assert msgs[-1] == (b"Z", b"I")
                    wire.send_msg(b"X", b"")
                    h.record({"case": f"allow_repl_{val}_{ver_label}", "ok": True})

        # 3. Invalid replication values MUST be rejected with NO K and NO Z.
        invalid_vals = ["maybe", "physical", "logical", "2", ""]
        for val in invalid_vals:
            if val:
                h.open_native(extra_params={"replication": val}, expect_ok=False)
            with h.raw_native() as wire:
                wire.send_startup(
                    common.PROTOCOL_VERSION_32,
                    [
                        ("user", "root"),
                        ("database", database),
                        ("replication", val),
                    ],
                )
                msgs = wire.read_until_ready()
                tags = [t.decode("latin1") for t, _ in msgs]
                assert "K" not in tags and "Z" not in tags, (val, tags)
                assert "E" in tags, (val, tags)
                h.record({"case": f"invalid_repl_{val or 'empty'}", "tags": tags})

        # 4. Clean reconnect inherits zero state from rejected replication connections.
        conn_clean = h.open_native(extra_params={"application_name": "pg16_010_clean"})
        assert pq.parameter_status(conn_clean, "application_name") == "pg16_010_clean"
        assert h.exec_ok(conn_clean, "SELECT 99")["rows_text"] == [["99"]]
        assert pq.transaction_status(conn_clean) == common.PQTRANS_IDLE
        h.close_conn(conn_clean)

        # Baseline connection B still healthy.
        assert h.exec_ok(conn_b, "SELECT 2")["rows_text"] == [["2"]]
        assert pq.parameter_status(conn_b, "application_name") == "pg16_010_b"
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_010_libpq: START-REPLICATION verified", flush=True)


if __name__ == "__main__":
    main()
