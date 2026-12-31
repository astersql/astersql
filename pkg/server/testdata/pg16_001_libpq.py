# Copyright 2026 AsterSQL.
"""Task 1 (START-FRAME): Startup framing, duplicate/alias conflict, length/UTF-8/NUL validation."""
from __future__ import annotations

from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def _raw_startup_expect_reject(
    h: common.Pg16Harness, label: str, payload: bytes
) -> dict[str, object]:
    with h.raw_native() as wire:
        wire.send_raw(payload)
        msgs = wire.read_until_ready()
    tags = [t.decode("latin1") for t, _ in msgs]
    assert "K" not in tags, (label, "unexpected BackendKeyData on rejected startup", tags)
    assert "Z" not in tags, (label, "unexpected ReadyForQuery on rejected startup", tags)
    err = None
    for tag, body in msgs:
        if tag == b"E":
            err = common.parse_error_fields(body)
            break
    entry = {"case": label, "tags": tags, "error": err}
    h.record(entry)
    return entry


def _pack_startup_raw(version: int, body: bytes) -> bytes:
    payload = struct.pack("!I", version) + body
    return struct.pack("!I", len(payload) + 4) + payload


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_001", port, database) as h:
        pq = h.pq
        # Baseline connection B kept open throughout the probe.
        conn_b = h.open_native(extra_params={"application_name": "pg16_001_b"})
        assert h.exec_ok(conn_b, "SELECT 1 AS ok")["rows_text"] == [["1"]]
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

        # 1. Valid libpq startup across protocol 3.0 and 3.2 (when libpq >= 18).
        versions = [("default", {})]
        if pq.lib_version() >= 180000:
            versions.extend(
                [
                    ("3.0", {"min_protocol_version": "3.0", "max_protocol_version": "3.0"}),
                    ("3.2", {"min_protocol_version": "3.2", "max_protocol_version": "3.2"}),
                ]
            )
        for vlabel, extra in versions:
            conn_a = h.open_native(extra_params=extra)
            assert pq.protocol_version(conn_a) == 3
            out = h.exec_ok(conn_a, "SELECT 1 AS ok")
            assert out["rows_text"] == [["1"]]
            assert pq.transaction_status(conn_a) == common.PQTRANS_IDLE
            h.record({"case": f"libpq_valid_{vlabel}", "ok": True})
            h.close_conn(conn_a)

        # Optional PG18 reference check.
        ref = h.open_reference()
        if ref is not None:
            assert h.exec_ok(ref, "SELECT 1 AS ok")["rows_text"] == [["1"]]
            h.close_conn(ref)

        # 2. Valid raw wire startup 3.0 and 3.2.
        for vname, ver in [
            ("raw_3.0", common.PROTOCOL_VERSION_30),
            ("raw_3.2", common.PROTOCOL_VERSION_32),
        ]:
            with h.raw_native() as wire:
                wire.send_startup(ver, [("user", "root"), ("database", database)])
                msgs = wire.read_until_ready()
                tags = [t.decode("latin1") for t, _ in msgs]
                assert "R" in tags and "K" in tags and "Z" in tags, (vname, tags)
                assert msgs[-1] == (b"Z", b"I"), (vname, msgs[-1])
                wire.send_msg(b"X", b"")
                h.record({"case": vname, "tags": tags})

        # 3. Duplicate exact key.
        _raw_startup_expect_reject(
            h,
            "duplicate_exact_key",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_32,
                b"user\x00root\x00database\x00"
                + database.encode()
                + b"\x00application_name\x00a\x00application_name\x00b\x00\x00",
            ),
        )

        # 4. Case-insensitive alias conflicts: TimeZone/timezone and DateStyle/datestyle.
        _raw_startup_expect_reject(
            h,
            "alias_conflict_timezone",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_32,
                b"user\x00root\x00database\x00"
                + database.encode()
                + b"\x00TimeZone\x00UTC\x00timezone\x00UTC\x00\x00",
            ),
        )
        _raw_startup_expect_reject(
            h,
            "alias_conflict_datestyle",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_30,
                b"user\x00root\x00database\x00"
                + database.encode()
                + b"\x00DateStyle\x00ISO\x00datestyle\x00ISO\x00\x00",
            ),
        )

        # 5. Invalid lengths: too small (4, 8) and exceeding MAX_STARTUP_LENGTH (10001).
        _raw_startup_expect_reject(h, "length_4", struct.pack("!I", 4))
        _raw_startup_expect_reject(
            h, "length_8", struct.pack("!II", 8, common.PROTOCOL_VERSION_32)
        )
        _raw_startup_expect_reject(
            h, "length_10001", struct.pack("!II", 10001, common.PROTOCOL_VERSION_32)
        )

        # 6. Invalid UTF-8 in parameter value and key.
        _raw_startup_expect_reject(
            h,
            "invalid_utf8_value",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_32,
                b"user\x00root\x00application_name\x00\xff\xfe\x00\x00",
            ),
        )
        _raw_startup_expect_reject(
            h,
            "invalid_utf8_key",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_32,
                b"user\x00root\x00\xff\xfe\x00val\x00\x00",
            ),
        )

        # 7. Missing terminating NUL and trailing bytes after terminator.
        _raw_startup_expect_reject(
            h,
            "missing_terminating_nul",
            _pack_startup_raw(common.PROTOCOL_VERSION_32, b"user\x00root\x00"),
        )
        _raw_startup_expect_reject(
            h,
            "missing_value_nul",
            _pack_startup_raw(common.PROTOCOL_VERSION_32, b"user\x00root"),
        )
        _raw_startup_expect_reject(
            h,
            "trailing_bytes_after_terminator",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_32,
                b"user\x00root\x00database\x00" + database.encode() + b"\x00\x00EXTRA",
            ),
        )

        # 8. Missing user and empty user.
        _raw_startup_expect_reject(
            h,
            "missing_user",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_32,
                b"database\x00" + database.encode() + b"\x00\x00",
            ),
        )
        _raw_startup_expect_reject(
            h,
            "empty_user",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_32,
                b"user\x00\x00database\x00" + database.encode() + b"\x00\x00",
            ),
        )

        # 9. Unknown ordinary parameter and unsupported options.
        _raw_startup_expect_reject(
            h,
            "unknown_ordinary_key",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_32,
                b"user\x00root\x00database\x00"
                + database.encode()
                + b"\x00pg16_unknown_key\x00val\x00\x00",
            ),
        )
        _raw_startup_expect_reject(
            h,
            "unsupported_options",
            _pack_startup_raw(
                common.PROTOCOL_VERSION_32,
                b"user\x00root\x00database\x00"
                + database.encode()
                + b"\x00options\x00-c pg16_nonexistent_guc=1\x00\x00",
            ),
        )
        h.open_native(
            extra_params={"options": "-c pg16_nonexistent_guc=1"}, expect_ok=False
        )

        # 10. Baseline connection B remains healthy after all malformed frames.
        assert h.exec_ok(conn_b, "SELECT 42 AS healthy")["rows_text"] == [["42"]]
        assert pq.parameter_status(conn_b, "application_name") == "pg16_001_b"
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_001_libpq: START-FRAME verified", flush=True)


if __name__ == "__main__":
    main()
