# Copyright 2026 AsterSQL.
"""pg16_070 (QUERY-TRANSPORT-BINARY-SEND): suspended portal Close, Terminate & abrupt EOF cleanup probe."""
from __future__ import annotations

import struct
import time
from typing import Any

from pg16_libpq_common import (
    PGRES_TUPLES_OK,
    PROTOCOL_VERSION_30,
    Pg16Harness,
    RawPgWire,
    main_args,
    observe,
)

TASK_ID = "pg16_070"
TABLE = "pg16_070_t"
INITIAL_ROWS = [["1", "10"], ["2", "20"], ["3", "30"]]


def raw_connect(h: Pg16Harness) -> RawPgWire:
    raw = h.raw_native()
    raw.send_startup(PROTOCOL_VERSION_30, [("user", "root"), ("database", h.database)])
    msgs = raw.read_until_ready()
    assert msgs and msgs[-1] == (b"Z", b"I"), ("raw startup failed", msgs)
    return raw


def wait_observer_initial(h: Pg16Harness, conn_b: Any, phase: str, timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    last_rows: list[list[str | None]] = []
    while True:
        res = h.exec_ok(conn_b, f"SELECT id, val FROM {TABLE} ORDER BY id")
        last_rows = res["rows_text"]
        if last_rows == INITIAL_ROWS:
            h.record({"phase": phase, "observer_b_rows": last_rows, "matches_initial": True})
            return
        if time.monotonic() >= deadline:
            raise AssertionError(f"{phase}: observer B saw {last_rows!r}, expected {INITIAL_ROWS!r}")
        time.sleep(0.05)


def open_suspended_binary_portal(
    raw: RawPgWire, stmt_name: str, portal_name: str, update_id: int, update_val: int
) -> None:
    raw.send_msg(b"Q", b"BEGIN\x00")
    assert raw.read_until_ready()[-1] == (b"Z", b"T")

    upd = f"UPDATE {TABLE} SET val = {update_val} WHERE id = {update_id}\x00".encode("utf-8")
    raw.send_msg(b"Q", upd)
    assert raw.read_until_ready()[-1] == (b"Z", b"T")

    scan_sql = f"SELECT id, val FROM {TABLE} ORDER BY id"
    raw.send_msg(b"P", RawPgWire.build_parse(stmt_name, scan_sql, []))
    raw.send_msg(b"B", RawPgWire.build_bind(portal_name, stmt_name, [], [], [1, 1]))
    raw.send_msg(b"D", RawPgWire.build_describe("P", portal_name))
    raw.send_msg(b"E", RawPgWire.build_execute(portal_name, 1))
    raw.send_msg(b"S", b"")
    msgs = raw.read_until_ready()
    tags = [t for t, _ in msgs]
    assert b"1" in tags and b"2" in tags and b"T" in tags and b"D" in tags, msgs
    assert b"s" in tags and b"C" not in tags, ("expected PortalSuspended without CommandComplete", msgs)
    assert msgs[-1] == (b"Z", b"T"), msgs

    row_desc = RawPgWire.parse_row_desc(next(b for t, b in msgs if t == b"T"))
    assert len(row_desc) == 2 and all(f["format"] == 1 for f in row_desc), row_desc
    data_rows = [RawPgWire.parse_data_row(b) for t, b in msgs if t == b"D"]
    assert len(data_rows) == 1, data_rows
    expected_first_val = update_val if update_id == 1 else 10
    assert data_rows[0] == [struct.pack("!i", 1), struct.pack("!i", expected_first_val)], data_rows


def run_probe(h: Pg16Harness) -> None:
    setup = h.open_native()
    h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
    h.exec_cmd(setup, f"DROP TABLE IF EXISTS {TABLE}")
    h.exec_cmd(setup, f"CREATE TABLE {TABLE} (id int PRIMARY KEY, val int NOT NULL)")
    h.exec_cmd(setup, f"INSERT INTO {TABLE} VALUES (1, 10), (2, 20), (3, 30)")

    conn_b = h.open_native()
    wait_observer_initial(h, conn_b, "initial_snapshot")

    # 1. Suspended portal with uncommitted UPDATE -> Close releases portal without committing
    with raw_connect(h) as raw1:
        open_suspended_binary_portal(raw1, "s_close", "p_close", 1, 110)

        raw1.send_msg(b"C", RawPgWire.build_close("P", "p_close"))
        raw1.send_msg(b"S", b"")
        close_msgs = raw1.read_until_ready()
        assert [t for t, _ in close_msgs] == [b"3", b"Z"], close_msgs
        assert close_msgs[-1] == (b"Z", b"T"), "Close must release portal without committing"

        # Confirm p_close is no longer registered
        raw1.send_msg(b"D", RawPgWire.build_describe("P", "p_close"))
        raw1.send_msg(b"S", b"")
        missing = raw1.read_until_ready()
        assert [t for t, _ in missing] == [b"E", b"Z"], missing
        assert RawPgWire.parse_error_fields(missing[0][1]).get("C") == "34000", missing
        assert missing[-1] == (b"Z", b"E")

        # Observer B must still see initial state
        wait_observer_initial(h, conn_b, "after_portal_close_before_rollback")

        raw1.send_msg(b"Q", b"ROLLBACK\x00")
        assert raw1.read_until_ready()[-1] == (b"Z", b"I")
        raw1.send_msg(b"X", b"")
    wait_observer_initial(h, conn_b, "after_case1_rollback")

    # 2. Suspended portal with uncommitted UPDATE -> Terminate rolls back uncommitted UPDATE
    with raw_connect(h) as raw2:
        open_suspended_binary_portal(raw2, "s_term", "p_term", 2, 220)
        raw2.send_msg(b"X", b"")
    wait_observer_initial(h, conn_b, "after_terminate_rollback")

    # 3. Suspended portal with uncommitted UPDATE -> Abrupt socket EOF rolls back uncommitted UPDATE
    raw3 = raw_connect(h)
    try:
        open_suspended_binary_portal(raw3, "s_eof", "p_eof", 3, 330)
    finally:
        # Abrupt close without sending Terminate ('X')
        raw3.close()
    wait_observer_initial(h, conn_b, "after_abrupt_eof_rollback")

    # 4. Abrupt socket EOF mid-binary-output stream (exercises server binary send write failure)
    raw4 = raw_connect(h)
    try:
        raw4.send_msg(b"Q", b"BEGIN\x00")
        assert raw4.read_until_ready()[-1] == (b"Z", b"T")
        raw4.send_msg(b"Q", f"UPDATE {TABLE} SET val = 440 WHERE id = 1\x00".encode("utf-8"))
        assert raw4.read_until_ready()[-1] == (b"Z", b"T")
        wide_sql = (
            f"SELECT t.id, t.val, repeat('x', 4096) AS pad "
            f"FROM {TABLE} t "
            "CROSS JOIN (SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 "
            "UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8) m "
            "ORDER BY t.id"
        )
        raw4.send_msg(b"P", RawPgWire.build_parse("s_wide", wide_sql, []))
        raw4.send_msg(b"B", RawPgWire.build_bind("p_wide", "s_wide", [], [], [1, 1, 1]))
        raw4.send_msg(b"E", RawPgWire.build_execute("p_wide", 0))
        raw4.send_msg(b"S", b"")
        # Read a single frame (ParseComplete) and immediately drop socket while binary DataRows stream
        first = raw4.read_msg()
        assert first is not None
    finally:
        raw4.close()
    wait_observer_initial(h, conn_b, "after_mid_stream_eof_rollback")

    # 5. Fresh connection A2 executes cleanly in both binary and text formats
    conn_a2 = h.open_native()
    n_four = h.run_four_directions(
        conn_a2,
        f"{TASK_ID}_a2_check",
        "SELECT $1::int4 AS v",
        23,
        "42",
        struct.pack("!i", 42),
        "42",
        struct.pack("!i", 42),
    )
    a2_rows = h.exec_ok(conn_a2, f"SELECT id, val FROM {TABLE} ORDER BY id")["rows_text"]
    assert a2_rows == INITIAL_ROWS, a2_rows
    a2_bin = observe(
        h.pq,
        h.pq.exec_params(
            conn_a2,
            f"SELECT id, val FROM {TABLE} ORDER BY id",
            result_format=1,
        ),
    )
    assert a2_bin["status"] == PGRES_TUPLES_OK and len(a2_bin["rows"]) == 3, a2_bin
    assert a2_bin["rows"][0] == [struct.pack("!i", 1).hex(), struct.pack("!i", 10).hex()], a2_bin
    h.record({"phase": "fresh_connection_a2", "rows": a2_rows, "ok": True})

    # Optional differential check against PostgreSQL 18 reference
    ref = h.open_reference()
    if ref is not None:
        r_four = h.run_four_directions(
            ref,
            f"{TASK_ID}_a2_check",
            "SELECT $1::int4 AS v",
            23,
            "42",
            struct.pack("!i", 42),
            "42",
            struct.pack("!i", 42),
        )
        for d in ("text_to_text", "text_to_binary", "binary_to_text", "binary_to_binary"):
            assert n_four["directions"][d]["rows"] == r_four["directions"][d]["rows"]
            assert n_four["directions"][d]["rows_text"] == r_four["directions"][d]["rows_text"]
        h.record({"phase": "reference_diff", "ok": True})


def main() -> None:
    port, database = main_args()
    with Pg16Harness(TASK_ID, port, database) as h:
        run_probe(h)


if __name__ == "__main__":
    main()
