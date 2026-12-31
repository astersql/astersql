# Copyright 2026 AsterSQL.
"""Task 11 (START-ORDER): Pre-auth / out-of-order Q/P/B/E rejected without executing writes; B unchanged."""
from __future__ import annotations

from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def _wire_msg(tag: bytes, body: bytes) -> bytes:
    return tag + struct.pack("!I", len(body) + 4) + body


def _startup_bytes(version: int, params: list[tuple[str, str]]) -> bytes:
    body = bytearray(struct.pack("!I", version))
    for k, v in params:
        body.extend(k.encode("utf-8") + b"\x00" + v.encode("utf-8") + b"\x00")
    body.append(0)
    return struct.pack("!I", len(body) + 4) + bytes(body)


def main() -> None:
    port, database = common.main_args()
    probe_tbl = "pg16_011_order_probe"

    with common.Pg16Harness("pg16_011", port, database) as h:
        pq = h.pq

        # Baseline connection B creates probe table and snapshots initial settings.
        conn_b = h.open_native(extra_params={"application_name": "pg16_011_b"})
        h.exec_cmd(conn_b, f"DROP TABLE IF EXISTS {probe_tbl}")
        h.exec_cmd(conn_b, f"CREATE TABLE {probe_tbl} (id int)")
        h.add_cleanup(f"DROP TABLE IF EXISTS {probe_tbl}")
        b_tz_before = h.exec_ok(conn_b, "SHOW TimeZone")["rows_text"][0][0]
        assert h.exec_ok(conn_b, f"SELECT count(*) FROM {probe_tbl}")["rows_text"] == [
            ["0"]
        ]

        # 1. Pre-startup Simple Query ('Q') with write side effect -> rejected, no K/Z.
        with h.raw_native() as wire:
            wire.send_raw(
                _wire_msg(b"Q", f"INSERT INTO {probe_tbl} VALUES (1)\x00".encode("utf-8"))
            )
            msgs = wire.read_until_ready()
            tags = [t.decode("latin1") for t, _ in msgs]
            assert "K" not in tags and "Z" not in tags and "C" not in tags, tags
            h.record({"case": "pre_startup_Q", "tags": tags})

        # 2. Pre-startup Parse/Bind/Execute/Sync ('P'/'B'/'E'/'S') with write side effect -> rejected.
        with h.raw_native() as wire:
            ext_payload = (
                _wire_msg(
                    b"P",
                    common.build_parse(
                        "s_ooo", f"INSERT INTO {probe_tbl} VALUES (2)", []
                    ),
                )
                + _wire_msg(b"B", common.build_bind("p_ooo", "s_ooo", [], [], []))
                + _wire_msg(b"E", common.build_execute("p_ooo", 0))
                + _wire_msg(b"S", b"")
            )
            wire.send_raw(ext_payload)
            msgs = wire.read_until_ready()
            tags = [t.decode("latin1") for t, _ in msgs]
            assert "K" not in tags and "Z" not in tags and "1" not in tags, tags
            h.record({"case": "pre_startup_PBES", "tags": tags})

        # 3. Pipelined failed-auth startup + immediate 'Q' write (3.0 and 3.2) -> write MUST NOT run.
        for ver_label, ver in [
            ("3.0", common.PROTOCOL_VERSION_30),
            ("3.2", common.PROTOCOL_VERSION_32),
        ]:
            with h.raw_native() as wire:
                bad_startup = _startup_bytes(
                    ver, [("user", f"{database}_nonexistent_user"), ("database", database)]
                )
                pipelined_q = _wire_msg(
                    b"Q", f"INSERT INTO {probe_tbl} VALUES (3)\x00".encode("utf-8")
                )
                wire.send_raw(bad_startup + pipelined_q)
                msgs = wire.read_until_ready()
                tags = [t.decode("latin1") for t, _ in msgs]
                assert "K" not in tags and "Z" not in tags and "C" not in tags, (
                    ver_label,
                    tags,
                )
                h.record({"case": f"pipelined_bad_auth_Q_{ver_label}", "tags": tags})

        # 4. Pipelined rejected-param startup + immediate 'P'/'B'/'E'/'S' write -> write MUST NOT run.
        with h.raw_native() as wire:
            bad_param_startup = _startup_bytes(
                common.PROTOCOL_VERSION_32,
                [
                    ("user", "root"),
                    ("database", database),
                    ("pg16_illegal_param", "1"),
                ],
            )
            pipelined_ext = (
                _wire_msg(
                    b"P",
                    common.build_parse(
                        "s_pipe", f"INSERT INTO {probe_tbl} VALUES (4)", []
                    ),
                )
                + _wire_msg(b"B", common.build_bind("p_pipe", "s_pipe", [], [], []))
                + _wire_msg(b"E", common.build_execute("p_pipe", 0))
                + _wire_msg(b"S", b"")
            )
            wire.send_raw(bad_param_startup + pipelined_ext)
            msgs = wire.read_until_ready()
            tags = [t.decode("latin1") for t, _ in msgs]
            assert "K" not in tags and "Z" not in tags and "C" not in tags, tags
            h.record({"case": "pipelined_bad_param_PBES", "tags": tags})

        # 5. Pipelined SSLRequest('N') + premature 'Q' instead of StartupMessage -> rejected, no write.
        with h.raw_native() as wire:
            wire.send_raw(struct.pack("!II", 8, common.SSL_REQUEST_CODE))
            ssl_reply = wire.sock.recv(1)
            assert ssl_reply in (b"N", b"S"), ssl_reply
            if ssl_reply == b"N":
                wire.send_raw(
                    _wire_msg(
                        b"Q", f"INSERT INTO {probe_tbl} VALUES (5)\x00".encode("utf-8")
                    )
                )
                msgs = wire.read_until_ready()
                tags = [t.decode("latin1") for t, _ in msgs]
                assert "K" not in tags and "Z" not in tags and "C" not in tags, tags
                h.record({"case": "post_ssl_refusal_premature_Q", "tags": tags})

        # 6. Verify ZERO writes landed, B settings unchanged, and a fresh libpq connection works.
        assert h.exec_ok(conn_b, f"SELECT count(*) FROM {probe_tbl}")["rows_text"] == [
            ["0"]
        ], "out-of-order pre-auth message executed a write!"
        assert pq.parameter_status(conn_b, "application_name") == "pg16_011_b"
        assert h.exec_ok(conn_b, "SHOW TimeZone")["rows_text"] == [[b_tz_before]]
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

        conn_fresh = h.open_native(extra_params={"application_name": "pg16_011_fresh"})
        assert h.exec_ok(conn_fresh, "SELECT 1")["rows_text"] == [["1"]]
        h.close_conn(conn_fresh)

    print("pg16_011_libpq: START-ORDER verified", flush=True)


if __name__ == "__main__":
    main()
