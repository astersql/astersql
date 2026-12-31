# Copyright 2026 AsterSQL.
"""pg16_071 (BINARY-CANCEL-CLEANUP): active CancelRequest during binary query, Sync I/E & rollback cleanup."""
from __future__ import annotations

import struct
import threading
import time
from typing import Any

from pg16_libpq_common import (
    PGRES_COMMAND_OK,
    PGRES_FATAL_ERROR,
    PQTRANS_IDLE,
    PQTRANS_INERROR,
    PROTOCOL_VERSION_30,
    Pg16Harness,
    RawPgWire,
    main_args,
    observe,
)

TASK_ID = "pg16_071"
TABLE = "pg16_071_t"
INITIAL_ROWS = [["1", "100"], ["2", "200"]]


def raw_connect_with_key(h: Pg16Harness) -> tuple[RawPgWire, int, bytes]:
    """Connect raw TCP wire and extract BackendKeyData (pid, secret). Never logs secret."""
    raw = h.raw_native(timeout=10.0)
    raw.send_startup(PROTOCOL_VERSION_30, [("user", "root"), ("database", h.database)])
    msgs = raw.read_until_ready()
    assert msgs and msgs[-1] == (b"Z", b"I"), ("raw startup failed", msgs)
    key_msgs = [b for t, b in msgs if t == b"K"]
    assert key_msgs and len(key_msgs[0]) >= 8, "missing BackendKeyData"
    (pid,) = struct.unpack_from("!I", key_msgs[0], 0)
    secret = key_msgs[0][4:]
    return raw, pid, secret


def detect_slow_binary_sql(h: Pg16Harness, conn: Any) -> str:
    """Choose an active slow binary-format query supported by the target server."""
    probe = observe(h.pq, h.pq.exec_simple(conn, "SELECT pg_sleep(0.01)"))
    if probe["status"] in (PGRES_COMMAND_OK, 2):
        return "SELECT pg_sleep(5.0), $1::int4 AS v"
    return (
        "WITH RECURSIVE r(n) AS ("
        "SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5000000"
        ") SELECT count(*)::int8, $1::int4 AS v FROM r"
    )


def run_libpq_active_cancel(
    h: Pg16Harness,
    conn: Any,
    observer: Any | None,
    side: str,
    explicit_tx: bool,
) -> None:
    slow_sql = detect_slow_binary_sql(h, conn)
    stmt = f"{TASK_ID}_{side}_{'tx' if explicit_tx else 'auto'}"
    prep = observe(h.pq, h.pq.prepare(conn, stmt, slow_sql, [23]))
    assert prep["status"] == PGRES_COMMAND_OK, (side, prep)

    if explicit_tx:
        h.exec_cmd(conn, "BEGIN")
        if observer is not None:
            h.exec_cmd(conn, f"UPDATE {TABLE} SET val = 999 WHERE id = 1")

    outcome: dict[str, Any] = {}
    started = threading.Event()
    param_bin = struct.pack("!i", 77)

    def worker() -> None:
        started.set()
        try:
            res = h.pq.exec_prepared(conn, stmt, [param_bin], [len(param_bin)], [1], 1)
            outcome["result"] = observe(h.pq, res)
        except BaseException as exc:  # pragma: no cover
            outcome["error"] = exc

    thread = threading.Thread(target=worker)
    thread.start()
    assert started.wait(timeout=5.0)
    time.sleep(0.15)
    assert thread.is_alive(), ("query completed too fast for active cancel", outcome)

    cancel_res = h.pq.cancel(conn)
    assert cancel_res, (side, "PQcancel failed", cancel_res)

    thread.join(timeout=10.0)
    assert not thread.is_alive(), (side, "cancelled binary query did not finish")
    if "error" in outcome:
        raise outcome["error"]

    res_obs = outcome["result"]
    assert res_obs["status"] == PGRES_FATAL_ERROR, (side, res_obs)
    assert res_obs["errors"]["C"] == "57014", (side, "expected query_canceled 57014", res_obs)
    assert res_obs["rows"] == [], (side, res_obs)

    tx_state = h.pq.transaction_status(conn)
    if explicit_tx:
        assert tx_state == PQTRANS_INERROR, (side, "expected PQTRANS_INERROR after cancel in tx", tx_state)
        h.exec_err(conn, "SELECT 1::int4", expected_sqlstates="25P02")
        h.exec_cmd(conn, "ROLLBACK")
        assert h.pq.transaction_status(conn) == PQTRANS_IDLE
        if observer is not None:
            b_rows = h.exec_ok(observer, f"SELECT id, val FROM {TABLE} ORDER BY id")["rows_text"]
            assert b_rows == INITIAL_ROWS, ("observer B saw uncommitted writes after cancel+ROLLBACK", b_rows)
    else:
        assert tx_state == PQTRANS_IDLE, (side, "expected PQTRANS_IDLE after autocommit cancel", tx_state)

    # Subsequent binary and text queries must succeed cleanly on the recovered connection
    post_stmt = f"{stmt}_post"
    h.run_four_directions(
        conn,
        post_stmt,
        "SELECT $1::int4 AS v",
        23,
        "123",
        struct.pack("!i", 123),
        "123",
        struct.pack("!i", 123),
    )
    h.record(
        {
            "phase": "libpq_active_cancel",
            "side": side,
            "explicit_tx": explicit_tx,
            "sqlstate": res_obs["errors"]["C"],
            "recovered_tx_status": h.pq.transaction_status(conn),
        }
    )


def run_raw_cancel_request(
    h: Pg16Harness,
    observer: Any,
    slow_sql: str,
    explicit_tx: bool,
) -> None:
    raw, pid, secret = raw_connect_with_key(h)
    try:
        if explicit_tx:
            raw.send_msg(b"Q", b"BEGIN\x00")
            assert raw.read_until_ready()[-1] == (b"Z", b"T")
            raw.send_msg(b"Q", f"UPDATE {TABLE} SET val = 888 WHERE id = 2\x00".encode("utf-8"))
            assert raw.read_until_ready()[-1] == (b"Z", b"T")

        stmt = "s_raw_cancel_tx" if explicit_tx else "s_raw_cancel_auto"
        portal = "p_raw_cancel_tx" if explicit_tx else "p_raw_cancel_auto"
        raw.send_msg(b"P", RawPgWire.build_parse(stmt, slow_sql, [23]))
        raw.send_msg(b"B", RawPgWire.build_bind(portal, stmt, [1], [struct.pack("!i", 55)], [1, 1]))
        raw.send_msg(b"E", RawPgWire.build_execute(portal, 0))
        raw.send_msg(b"H", b"")  # Flush without Sync so we observe Sync recovery explicitly

        msgs: list[tuple[bytes, bytes]] = []
        worker_err: list[BaseException] = []

        def reader() -> None:
            try:
                while True:
                    msg = raw.read_msg()
                    if msg is None:
                        break
                    msgs.append(msg)
                    if msg[0] in (b"E", b"C"):
                        break
            except BaseException as exc:  # pragma: no cover
                worker_err.append(exc)

        thread = threading.Thread(target=reader)
        thread.start()
        time.sleep(0.15)
        assert thread.is_alive(), ("raw binary query finished before cancel", msgs)

        # Send genuine PostgreSQL CancelRequest on a separate short-lived TCP connection
        with h.raw_native(timeout=5.0) as cancel_sock:
            cancel_sock.send_cancel(pid, secret)

        thread.join(timeout=10.0)
        assert not thread.is_alive(), "raw cancelled query did not finish"
        if worker_err:
            raise worker_err[0]

        tags = [t for t, _ in msgs]
        assert b"E" in tags and b"C" not in tags, ("expected ErrorResponse without CommandComplete", msgs)
        err_fields = RawPgWire.parse_error_fields(next(b for t, b in msgs if t == b"E"))
        assert err_fields.get("C") == "57014", err_fields

        # Explicit Sync must cleanly recover to I (autocommit) or E (failed explicit tx)
        raw.send_msg(b"S", b"")
        sync_msgs = raw.read_until_ready()
        expected_z = b"E" if explicit_tx else b"I"
        assert sync_msgs == [(b"Z", expected_z)], (explicit_tx, sync_msgs)

        if explicit_tx:
            raw.send_msg(b"Q", b"ROLLBACK\x00")
            assert raw.read_until_ready()[-1] == (b"Z", b"I")
            b_rows = h.exec_ok(observer, f"SELECT id, val FROM {TABLE} ORDER BY id")["rows_text"]
            assert b_rows == INITIAL_ROWS, ("observer B saw dirty state after raw cancel+ROLLBACK", b_rows)

        # Follow-up binary query on the same wire connection must succeed cleanly
        raw.send_msg(b"P", RawPgWire.build_parse("s_ok", "SELECT $1::int4 AS v", [23]))
        raw.send_msg(b"B", RawPgWire.build_bind("", "s_ok", [1], [struct.pack("!i", 321)], [1]))
        raw.send_msg(b"E", RawPgWire.build_execute("", 0))
        raw.send_msg(b"S", b"")
        ok_msgs = raw.read_until_ready()
        ok_rows = [RawPgWire.parse_data_row(b) for t, b in ok_msgs if t == b"D"]
        assert ok_rows == [[struct.pack("!i", 321)]], ok_msgs
        assert ok_msgs[-1] == (b"Z", b"I")
        raw.send_msg(b"X", b"")

        h.record(
            {
                "phase": "raw_cancel_request",
                "explicit_tx": explicit_tx,
                "sqlstate": err_fields.get("C"),
                "sync_tx_status": expected_z.decode("ascii"),
                "post_binary_ok": True,
            }
        )
    finally:
        raw.close()


def run_probe(h: Pg16Harness) -> None:
    setup = h.open_native()
    h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
    h.exec_cmd(setup, f"DROP TABLE IF EXISTS {TABLE}")
    h.exec_cmd(setup, f"CREATE TABLE {TABLE} (id int PRIMARY KEY, val int NOT NULL)")
    h.exec_cmd(setup, f"INSERT INTO {TABLE} VALUES (1, 100), (2, 200)")

    conn_b = h.open_native()
    assert h.exec_ok(conn_b, f"SELECT id, val FROM {TABLE} ORDER BY id")["rows_text"] == INITIAL_ROWS

    # 1. Active libpq PQcancel on native (autocommit and explicit tx with uncommitted UPDATE)
    conn_a = h.open_native()
    run_libpq_active_cancel(h, conn_a, conn_b, side="native", explicit_tx=False)
    run_libpq_active_cancel(h, conn_a, conn_b, side="native", explicit_tx=True)

    # 2. Active raw TCP CancelRequest on native (autocommit and explicit tx with uncommitted UPDATE)
    slow_sql = detect_slow_binary_sql(h, setup)
    run_raw_cancel_request(h, conn_b, slow_sql, explicit_tx=False)
    run_raw_cancel_request(h, conn_b, slow_sql, explicit_tx=True)

    # 3. Differential check against PostgreSQL 18 reference when PG18_REFERENCE_DSN is set
    ref = h.open_reference()
    if ref is not None:
        run_libpq_active_cancel(h, ref, None, side="reference", explicit_tx=False)
        run_libpq_active_cancel(h, ref, None, side="reference", explicit_tx=True)


def main() -> None:
    port, database = main_args()
    with Pg16Harness(TASK_ID, port, database) as h:
        run_probe(h)


if __name__ == "__main__":
    main()
