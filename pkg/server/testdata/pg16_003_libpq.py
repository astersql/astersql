# Copyright 2026 AsterSQL.
"""Task 3 (START-AUTH-DATABASE): Auth before use_db, explicit vs default DB, missing DB 3D000."""
from __future__ import annotations

from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def _raw_startup_result(
    h: common.Pg16Harness, version: int, params: list[tuple[str, str]]
) -> tuple[list[str], dict[str, str] | None, list[tuple[bytes, bytes]]]:
    with h.raw_native() as wire:
        wire.send_startup(version, params)
        msgs = wire.read_until_ready()
        tags = [t.decode("latin1") for t, _ in msgs]
        err = None
        for tag, body in msgs:
            if tag == b"E":
                err = common.parse_error_fields(body)
                break
        if "Z" in tags:
            wire.send_msg(b"X", b"")
        return tags, err, msgs


def main() -> None:
    port, database = common.main_args()
    explicit_db = f"{database}_exp003"
    missing_db = f"{database}_missing003"
    bad_user = f"{database}_nouser003"

    with common.Pg16Harness("pg16_003", port, database) as h:
        pq = h.pq
        conn_b = h.open_native(extra_params={"application_name": "pg16_003_b"})
        assert h.exec_ok(conn_b, "SELECT current_database()")["rows_text"] == [[database]]
        assert pq.db(conn_b) == database
        assert pq.user(conn_b) == "root"

        # 1. Explicit database creation & connection across 3.0 and 3.2.
        h.exec_cmd(conn_b, f"CREATE DATABASE {explicit_db}")
        h.add_cleanup(f"DROP DATABASE IF EXISTS {explicit_db}")

        versions = [("default", {})]
        if pq.lib_version() >= 180000:
            versions.extend(
                [
                    ("3.0", {"min_protocol_version": "3.0", "max_protocol_version": "3.0"}),
                    ("3.2", {"min_protocol_version": "3.2", "max_protocol_version": "3.2"}),
                ]
            )
        for vlabel, extra in versions:
            conn_exp = h.open_native(database=explicit_db, extra_params=extra)
            assert pq.db(conn_exp) == explicit_db
            assert h.exec_ok(conn_exp, "SELECT current_database()")["rows_text"] == [
                [explicit_db]
            ]
            h.record({"case": f"explicit_db_{vlabel}", "database": explicit_db})
            h.close_conn(conn_exp)

        # 2. Missing explicit database -> 3D000 and NO K/Z.
        h.open_native(database=missing_db, expect_ok=False)
        for vlabel, ver in [
            ("3.0", common.PROTOCOL_VERSION_30),
            ("3.2", common.PROTOCOL_VERSION_32),
        ]:
            tags, err, _ = _raw_startup_result(
                h, ver, [("user", "root"), ("database", missing_db)]
            )
            assert "K" not in tags and "Z" not in tags, (vlabel, tags)
            assert err is not None and err.get("C") == "3D000", (vlabel, err)
            h.record({"case": f"missing_db_{vlabel}", "sqlstate": err.get("C")})

        # 3. Bad credentials targeting MISSING database -> must fail auth BEFORE use_db
        #    (must NOT return 3D000 and must NOT emit K/Z).
        h.open_native(
            database=missing_db,
            user=bad_user,
            password="invalid_test_pw_003",
            expect_ok=False,
        )
        tags_bad_miss, err_bad_miss, _ = _raw_startup_result(
            h, common.PROTOCOL_VERSION_32, [("user", bad_user), ("database", missing_db)]
        )
        assert "K" not in tags_bad_miss and "Z" not in tags_bad_miss, tags_bad_miss
        if err_bad_miss is not None:
            assert err_bad_miss.get("C") != "3D000", (
                "auth must happen before use_db",
                err_bad_miss,
            )
        h.record(
            {
                "case": "bad_user_missing_db_auth_first",
                "tags": tags_bad_miss,
                "sqlstate": err_bad_miss.get("C") if err_bad_miss else None,
            }
        )

        # 4. Bad credentials targeting EXISTING database -> rejected, never enters DB, no K/Z.
        h.open_native(
            database=database,
            user=bad_user,
            password="invalid_test_pw_003",
            expect_ok=False,
        )
        tags_bad_ok, err_bad_ok, _ = _raw_startup_result(
            h, common.PROTOCOL_VERSION_32, [("user", bad_user), ("database", database)]
        )
        assert "K" not in tags_bad_ok and "Z" not in tags_bad_ok, tags_bad_ok
        h.record(
            {
                "case": "bad_user_existing_db",
                "tags": tags_bad_ok,
                "sqlstate": err_bad_ok.get("C") if err_bad_ok else None,
            }
        )

        # 5. Default user-named database (omitted database parameter, and empty database="").
        for label, params in [
            ("omitted_database", [("user", "root")]),
            ("empty_database", [("user", "root"), ("database", "")]),
        ]:
            with h.raw_native() as wire:
                wire.send_startup(common.PROTOCOL_VERSION_32, params)
                msgs = wire.read_until_ready()
                tags = [t.decode("latin1") for t, _ in msgs]
                if "Z" in tags:
                    # If user-named DB "root" exists, current_database() must be "root".
                    wire.send_msg(b"Q", b"SELECT current_database()\x00")
                    qmsgs = wire.read_until_ready()
                    rows = [
                        common.parse_data_row(body)
                        for tag, body in qmsgs
                        if tag == b"D"
                    ]
                    assert rows and rows[0][0] == b"root", (label, rows)
                    wire.send_msg(b"X", b"")
                    h.record({"case": label, "selected_db": "root"})
                else:
                    assert "K" not in tags and "Z" not in tags, (label, tags)
                    err = next(
                        (
                            common.parse_error_fields(body)
                            for tag, body in msgs
                            if tag == b"E"
                        ),
                        None,
                    )
                    assert err is not None and err.get("C") == "3D000", (label, err)
                    h.record({"case": label, "sqlstate": err.get("C")})

        # 6. Optional PG18 reference check.
        ref = h.open_reference()
        if ref is not None:
            ref_db = h.exec_ok(ref, "SELECT current_database()")["rows_text"][0][0]
            assert ref_db == pq.db(ref)
            h.close_conn(ref)

        # 7. Connection B remains healthy on original database.
        assert h.exec_ok(conn_b, "SELECT current_database()")["rows_text"] == [[database]]
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_003_libpq: START-AUTH-DATABASE verified", flush=True)


if __name__ == "__main__":
    main()
