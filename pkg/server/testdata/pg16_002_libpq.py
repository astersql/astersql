# Copyright 2026 AsterSQL.
"""Task 2 (START-VERSION-KEY): Minor version negotiation, _pq_.probe, K key lengths, CancelRequest."""
from __future__ import annotations

from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def _parse_negotiate_version(body: bytes) -> tuple[int, list[str]]:
    newest_minor, count = struct.unpack_from("!II", body, 0)
    pos = 8
    options: list[str] = []
    for _ in range(count):
        end = body.index(0, pos)
        options.append(body[pos:end].decode("utf-8", errors="replace"))
        pos = end + 1
    assert pos == len(body), (pos, len(body))
    return newest_minor, options


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_002", port, database) as h:
        pq = h.pq
        conn_b = h.open_native(extra_params={"application_name": "pg16_002_b"})
        assert h.exec_ok(conn_b, "SELECT 1")["rows_text"] == [["1"]]

        # 1. Real libpq 3.0 and 3.2 connections.
        if pq.lib_version() >= 180000:
            for vstr in ("3.0", "3.2"):
                conn = h.open_native(
                    extra_params={
                        "min_protocol_version": vstr,
                        "max_protocol_version": vstr,
                    }
                )
                assert pq.protocol_version(conn) == 3
                assert pq.backend_pid(conn) > 0
                assert h.exec_ok(conn, "SELECT 1")["rows_text"] == [["1"]]
                h.record({"case": f"libpq_proto_{vstr}", "pid": pq.backend_pid(conn)})
                h.close_conn(conn)

        # 2. Raw wire 3.0 -> K length == 8 (4-byte PID + 4-byte secret).
        with h.raw_native() as wire30:
            wire30.send_startup(
                common.PROTOCOL_VERSION_30, [("user", "root"), ("database", database)]
            )
            msgs30 = wire30.read_until_ready()
            k_msgs = [body for tag, body in msgs30 if tag == b"K"]
            assert len(k_msgs) == 1, ("expected 1 K in 3.0", [t for t, _ in msgs30])
            assert len(k_msgs[0]) == 8, ("3.0 K length must be 8", len(k_msgs[0]))
            assert msgs30[-1] == (b"Z", b"I")
            wire30.send_msg(b"X", b"")
            h.record({"case": "raw_3.0_k_len", "k_len": len(k_msgs[0])})

        # 3. Raw wire 3.2 -> K length == 36 (4-byte PID + 32-byte secret).
        with h.raw_native() as wire32:
            wire32.send_startup(
                common.PROTOCOL_VERSION_32, [("user", "root"), ("database", database)]
            )
            msgs32 = wire32.read_until_ready()
            k_msgs = [body for tag, body in msgs32 if tag == b"K"]
            assert len(k_msgs) == 1, ("expected 1 K in 3.2", [t for t, _ in msgs32])
            assert len(k_msgs[0]) == 36, ("3.2 K length must be 36", len(k_msgs[0]))
            assert msgs32[-1] == (b"Z", b"I")
            pid32 = struct.unpack_from("!I", k_msgs[0], 0)[0]
            secret32 = k_msgs[0][4:]
            assert len(secret32) == 32
            h.record({"case": "raw_3.2_k_len", "k_len": len(k_msgs[0]), "pid": pid32})

            # 8. Non-truncating CancelRequest test:
            # First mutate the last byte of the 32-byte secret; must NOT match or break connection.
            mutated = bytearray(secret32)
            mutated[-1] ^= 0xFF
            with h.raw_native() as cancel_bad:
                cancel_bad.send_cancel(pid32, bytes(mutated))
                assert cancel_bad.read_msg() is None
            # Send full 32-byte secret (length 44 frame) on idle connection: accepted/closed cleanly.
            with h.raw_native() as cancel_full:
                cancel_full.send_cancel(pid32, secret32)
                assert cancel_full.read_msg() is None
            # Connection must still be usable after idle cancel.
            wire32.send_msg(b"Q", b"SELECT 7\x00")
            q_msgs = wire32.read_until_ready()
            assert q_msgs[-1] == (b"Z", b"I"), [t for t, _ in q_msgs]
            wire32.send_msg(b"X", b"")
            h.record({"case": "cancel_3.2_non_truncating", "ok": True})

        # 4. Protocol 3.1 (same major version 3).
        with h.raw_native() as wire31:
            wire31.send_startup(
                common.PROTOCOL_VERSION_31, [("user", "root"), ("database", database)]
            )
            msgs31 = wire31.read_until_ready()
            tags31 = [t.decode("latin1") for t, _ in msgs31]
            assert "K" in tags31 and "Z" in tags31, ("3.1 startup failed", tags31)
            k31 = next(body for tag, body in msgs31 if tag == b"K")
            assert len(k31) in (8, 36), ("unexpected 3.1 K len", len(k31))
            wire31.send_msg(b"X", b"")
            h.record({"case": "raw_3.1", "tags": tags31, "k_len": len(k31)})

        # 5. Protocol 3.3 (higher minor version) -> NegotiateProtocolVersion ('v').
        proto_33 = (3 << 16) | 3
        with h.raw_native() as wire33:
            wire33.send_startup(proto_33, [("user", "root"), ("database", database)])
            msgs33 = wire33.read_until_ready()
            tags33 = [t.decode("latin1") for t, _ in msgs33]
            assert "v" in tags33, ("expected NegotiateProtocolVersion 'v' for 3.3", tags33)
            assert "K" in tags33 and "Z" in tags33, ("3.3 did not complete startup", tags33)
            v_body = next(body for tag, body in msgs33 if tag == b"v")
            newest_minor, unrec = _parse_negotiate_version(v_body)
            assert (newest_minor >> 16) == 3 and (newest_minor & 0xFFFF) <= 2, newest_minor
            assert unrec == [], unrec
            k33 = next(body for tag, body in msgs33 if tag == b"K")
            expected_k = 8 if newest_minor == common.PROTOCOL_VERSION_30 else 36
            assert len(k33) == expected_k, (newest_minor, len(k33), expected_k)
            wire33.send_msg(b"X", b"")
            h.record(
                {
                    "case": "raw_3.3_negotiate",
                    "newest_minor": newest_minor,
                    "unrecognized": unrec,
                    "k_len": len(k33),
                }
            )

        # 6. Unknown _pq_.probe protocol option -> 'v' reports "_pq_.probe" then continues.
        for label, ver in [
            ("pq_probe_3.0", common.PROTOCOL_VERSION_30),
            ("pq_probe_3.2", common.PROTOCOL_VERSION_32),
        ]:
            with h.raw_native() as wirep:
                wirep.send_startup(
                    ver,
                    [("user", "root"), ("database", database), ("_pq_.probe", "1")],
                )
                msgsp = wirep.read_until_ready()
                tagsp = [t.decode("latin1") for t, _ in msgsp]
                assert "v" in tagsp and "K" in tagsp and "Z" in tagsp, (label, tagsp)
                v_body = next(body for tag, body in msgsp if tag == b"v")
                newest_minor, unrec = _parse_negotiate_version(v_body)
                assert unrec == ["_pq_.probe"], (label, unrec)
                wirep.send_msg(b"X", b"")
                h.record(
                    {
                        "case": label,
                        "newest_minor": newest_minor,
                        "unrecognized": unrec,
                    }
                )

        # 7. Unsupported major versions (2.0 and 4.0) -> reject/close without K/Z.
        for label, bad_ver in [("major_2.0", 2 << 16), ("major_4.0", 4 << 16)]:
            with h.raw_native() as wire_bad:
                wire_bad.send_startup(
                    bad_ver, [("user", "root"), ("database", database)]
                )
                msgs_bad = wire_bad.read_until_ready()
                tags_bad = [t.decode("latin1") for t, _ in msgs_bad]
                assert "K" not in tags_bad and "Z" not in tags_bad, (label, tags_bad)
                h.record({"case": label, "tags": tags_bad})

        # Baseline connection B still healthy.
        assert h.exec_ok(conn_b, "SELECT 2")["rows_text"] == [["2"]]
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_002_libpq: START-VERSION-KEY verified", flush=True)


if __name__ == "__main__":
    main()
