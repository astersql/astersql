# Copyright 2026 AsterSQL.
"""Task 14 (QUERY-SIMPLE): Simple query lifecycle, empty query, write tag, error recovery, B readback."""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_014"
PROTOCOLS = (("3.0", 0x00030000), ("3.2", 0x00030002))


def _tag(t) -> str:
    return t.decode("ascii") if isinstance(t, (bytes, bytearray)) else str(t)


def _drain_ready(w: RawPgWire) -> list[tuple[str, bytes]]:
    raw = w.read_until_ready()
    msgs = raw[0] if isinstance(raw, tuple) and len(raw) == 2 and isinstance(raw[0], list) else list(raw)
    return [(_tag(t), b) for t, b in msgs]


def _close_raw(w: RawPgWire | None) -> None:
    if w is None:
        return
    try:
        w.send_msg(b"X", b"")
    except Exception:
        pass
    close = getattr(w, "close", None)
    if callable(close):
        try:
            close()
            return
        except Exception:
            pass
    sock = getattr(w, "sock", None)
    if sock is not None:
        try:
            sock.close()
        except Exception:
            pass


def _open_raw(h: Pg16Harness, database: str, proto_int: int) -> RawPgWire:
    w = h.raw_native(timeout=5.0)
    w.send_startup(
        proto_int,
        [
            ("user", "root"),
            ("database", database),
            ("client_encoding", "UTF8"),
            ("TimeZone", "UTC"),
        ],
    )
    msgs = _drain_ready(w)
    assert any(t == "Z" and b == b"I" for t, b in msgs), f"startup did not reach Z(I): {msgs}"
    return w


def _decode_rows(w: RawPgWire, msgs: list[tuple[str, bytes]]) -> list[list[str | None]]:
    out = []
    for t, b in msgs:
        if t == "D":
            cols = w.parse_data_row(b)
            out.append([None if c is None else c.decode("utf-8") for c in cols])
    return out


def _read_snapshot(h: Pg16Harness, conn) -> list[list[str | None]]:
    res = h.exec_ok(conn, f"SELECT id, v FROM {TABLE} ORDER BY id")
    return res["rows_text"]


def _seed_table(h: Pg16Harness, conn) -> None:
    h.exec_cmd(conn, f"DROP TABLE IF EXISTS {TABLE}")
    h.exec_cmd(conn, f"CREATE TABLE {TABLE} (id integer PRIMARY KEY, v integer NOT NULL)")
    h.exec_cmd(conn, f"INSERT INTO {TABLE} VALUES (1, 10), (2, 20)")


def _run_libpq_suite(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)

    # 1. Single Q returning rows
    res_all = h.exec_ok(conn_a, f"SELECT id, v FROM {TABLE} ORDER BY id")
    assert len(res_all["rows"]) == 2, res_all
    assert res_all["command"] == "SELECT 2", res_all
    assert h.pq.transaction_status(conn_a) == 0
    h.record(
        {
            "case": "simple_select_rows",
            "side": side,
            "protocol": proto_label,
            "command": res_all["command"],
            "row_count": len(res_all["rows"]),
            "txn_status": h.pq.transaction_status(conn_a),
        }
    )

    # 2. Single Q returning zero rows
    res_zero = h.exec_ok(conn_a, f"SELECT id FROM {TABLE} WHERE id = 99")
    assert len(res_zero["rows"]) == 0, res_zero
    assert res_zero["command"] == "SELECT 0", res_zero
    assert h.pq.transaction_status(conn_a) == 0
    h.record(
        {
            "case": "simple_select_zero",
            "side": side,
            "protocol": proto_label,
            "command": res_zero["command"],
            "row_count": 0,
            "txn_status": h.pq.transaction_status(conn_a),
        }
    )

    # 3. Empty, whitespace, comment-only -> PGRES_EMPTY_QUERY (status 0)
    for label, sql in (
        ("empty_str", ""),
        ("whitespace", "   \t\n  "),
        ("comment_only", "/* empty */"),
    ):
        raw_res = h.pq.exec_simple(conn_a, sql)
        out = observe(h.pq, raw_res) if not isinstance(raw_res, dict) else raw_res
        assert out["status"] == 0, (label, out)
        assert h.pq.transaction_status(conn_a) == 0
        h.record(
            {
                "case": f"simple_{label}",
                "side": side,
                "protocol": proto_label,
                "status": out["status"],
                "txn_status": h.pq.transaction_status(conn_a),
            }
        )

    # 4. UPDATE write tag + B readback
    res_upd = h.exec_cmd(conn_a, f"UPDATE {TABLE} SET v = 21 WHERE id = 2")
    assert res_upd["command"] == "UPDATE 1", res_upd
    assert h.pq.transaction_status(conn_a) == 0
    snap_b = _read_snapshot(h, conn_b)
    assert snap_b == [["1", "10"], ["2", "21"]], snap_b
    h.record(
        {
            "case": "simple_update_readback",
            "side": side,
            "protocol": proto_label,
            "command": res_upd["command"],
            "b_snapshot": snap_b,
        }
    )

    # 5. Syntax error and exec error from Idle -> stays Idle and recovers
    err_syn_i = h.exec_err(conn_a, "SELECT FROM")
    assert h.pq.transaction_status(conn_a) == 0
    rec_i = h.exec_ok(conn_a, "SELECT 1")
    assert len(rec_i["rows"]) == 1

    err_pk_i = h.exec_err(conn_a, f"INSERT INTO {TABLE} VALUES (1, 99)", expected_sqlstates=["23505"])
    assert h.pq.transaction_status(conn_a) == 0
    rec_i2 = h.exec_ok(conn_a, "SELECT 1")
    assert len(rec_i2["rows"]) == 1
    h.record(
        {
            "case": "simple_errors_from_idle",
            "side": side,
            "protocol": proto_label,
            "syntax_sqlstate": err_syn_i.get("sqlstate") or err_syn_i.get("errors", {}).get("C"),
            "pk_sqlstate": err_pk_i.get("sqlstate") or err_pk_i.get("errors", {}).get("C"),
            "recovered": True,
        }
    )

    # 6. Syntax error and exec error from explicit transaction T -> E -> ROLLBACK -> I
    for err_kind, bad_sql, states in (
        ("syntax_in_txn", "SELECT FROM", None),
        ("exec_in_txn", f"INSERT INTO {TABLE} VALUES (1, 99)", ["23505"]),
    ):
        h.exec_cmd(conn_a, "BEGIN")
        assert h.pq.transaction_status(conn_a) == 2  # PQTRANS_INTRANS
        h.exec_cmd(conn_a, f"UPDATE {TABLE} SET v = 99 WHERE id = 1")
        err_t = h.exec_err(conn_a, bad_sql, expected_sqlstates=states)
        assert h.pq.transaction_status(conn_a) == 3  # PQTRANS_INERROR
        err_aborted = h.exec_err(conn_a, "SELECT 1", expected_sqlstates=["25P02"])
        assert h.pq.transaction_status(conn_a) == 3
        h.exec_cmd(conn_a, "ROLLBACK")
        assert h.pq.transaction_status(conn_a) == 0
        rec_t = h.exec_ok(conn_a, "SELECT 1")
        assert len(rec_t["rows"]) == 1
        snap_b2 = _read_snapshot(h, conn_b)
        assert snap_b2 == snap_b, (snap_b2, snap_b)
        h.record(
            {
                "case": f"simple_{err_kind}",
                "side": side,
                "protocol": proto_label,
                "sqlstate": err_t.get("sqlstate") or err_t.get("errors", {}).get("C"),
                "aborted_sqlstate": err_aborted.get("sqlstate") or err_aborted.get("errors", {}).get("C"),
                "b_snapshot_preserved": True,
            }
        )


def _run_wire_suite(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    w = _open_raw(h, database, proto_int)
    try:
        # 1. Rows query: T, D, D, C(SELECT 2), Z(I); exactly 1 Z, no 1/2/3
        w.send_msg(b"Q", f"SELECT id, v FROM {TABLE} ORDER BY id\x00".encode())
        msgs = _drain_ready(w)
        tags = [t for t, _ in msgs]
        assert tags == ["T", "D", "D", "C", "Z"], (proto_label, tags)
        assert msgs[-1][1] == b"I"
        assert msgs[-2][1].rstrip(b"\x00") == b"SELECT 2"
        assert _decode_rows(w, msgs) == [["1", "10"], ["2", "20"]]
        assert not any(t in ("1", "2", "3") for t in tags)

        # 2. Zero rows: T, C(SELECT 0), Z(I)
        w.send_msg(b"Q", f"SELECT id FROM {TABLE} WHERE id = 99\x00".encode())
        msgs = _drain_ready(w)
        tags = [t for t, _ in msgs]
        assert tags == ["T", "C", "Z"], (proto_label, tags)
        assert msgs[-2][1].rstrip(b"\x00") == b"SELECT 0"
        assert msgs[-1][1] == b"I"

        # 3. Empty / whitespace / comment -> I (EmptyQueryResponse), Z(I)
        for label, sql in (("empty", ""), ("space", "   \n\t "), ("comment", "/* empty */")):
            w.send_msg(b"Q", sql.encode() + b"\x00")
            msgs = _drain_ready(w)
            tags = [t for t, _ in msgs]
            assert tags == ["I", "Z"], (proto_label, label, tags)
            assert msgs[-1][1] == b"I"

        # 4. UPDATE write tag: C(UPDATE 1), Z(I) + B readback
        w.send_msg(b"Q", f"UPDATE {TABLE} SET v = 21 WHERE id = 2\x00".encode())
        msgs = _drain_ready(w)
        tags = [t for t, _ in msgs]
        assert tags == ["C", "Z"], (proto_label, tags)
        assert msgs[0][1].rstrip(b"\x00") == b"UPDATE 1"
        assert msgs[-1][1] == b"I"
        snap_b = _read_snapshot(h, conn_b)
        assert snap_b == [["1", "10"], ["2", "21"]], snap_b

        # 5. Error from I -> Z(I) and recovery
        w.send_msg(b"Q", b"SELECT FROM\x00")
        msgs = _drain_ready(w)
        assert [t for t, _ in msgs] == ["E", "Z"], msgs
        assert msgs[-1][1] == b"I"

        w.send_msg(b"Q", b"SELECT 1\x00")
        msgs = _drain_ready(w)
        assert [t for t, _ in msgs] == ["T", "D", "C", "Z"], msgs
        assert msgs[-1][1] == b"I"

        # 6. Error from T -> Z(E) -> ROLLBACK -> Z(I)
        w.send_msg(b"Q", b"BEGIN\x00")
        msgs = _drain_ready(w)
        assert msgs[-1] == ("Z", b"T"), msgs

        w.send_msg(b"Q", f"INSERT INTO {TABLE} VALUES (1, 99)\x00".encode())
        msgs = _drain_ready(w)
        assert [t for t, _ in msgs] == ["E", "Z"], msgs
        assert msgs[-1][1] == b"E"
        err_fields = w.parse_error_fields(msgs[0][1])
        assert err_fields.get("C") == "23505", err_fields

        w.send_msg(b"Q", b"ROLLBACK\x00")
        msgs = _drain_ready(w)
        assert msgs[-1] == ("Z", b"I"), msgs

        h.record(
            {
                "case": "simple_wire_cycle",
                "side": "native_wire",
                "protocol": proto_label,
                "sync_z_per_q": 1,
                "pk_sqlstate": err_fields.get("C"),
                "recovered": True,
            }
        )
    finally:
        _close_raw(w)


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_014", port, database) as h:
        conn_cleanup = h.open_native(database=database)
        try:
            for proto_label, proto_int in PROTOCOLS:
                extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
                conn_a = h.open_native(database=database, extra_params=extra)
                conn_b = h.open_native(database=database, extra_params=extra)
                _run_libpq_suite(h, "native", conn_a, conn_b, proto_label)
                _run_wire_suite(h, database, conn_b, proto_label, proto_int)

                ref_a = h.open_reference(extra_params=extra)
                if ref_a is not None:
                    ref_b = h.open_reference(extra_params=extra)
                    _run_libpq_suite(h, "reference", ref_a, ref_b, proto_label)
                    h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")
        finally:
            try:
                if h.pq.transaction_status(conn_cleanup) in (2, 3):
                    h.exec_cmd(conn_cleanup, "ROLLBACK")
                h.exec_cmd(conn_cleanup, f"DROP TABLE IF EXISTS {TABLE}")
            except Exception:
                pass


if __name__ == "__main__":
    main()
