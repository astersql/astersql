# Copyright 2026 AsterSQL.
"""Task 15 (QUERY-EXTENDED): Extended protocol P/B/D/E/H/S lifecycle, empty Parse, Flush before Sync, multi-stmt rejection."""
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_015"
PROTOCOLS = (("3.0", 0x00030000), ("3.2", 0x00030002))


def _tag(t) -> str:
    return t.decode("ascii") if isinstance(t, (bytes, bytearray)) else str(t)


def _send_built(w: RawPgWire, tag: bytes, payload: bytes) -> None:
    if len(payload) >= 5 and payload[:1] == tag and struct.unpack("!I", payload[1:5])[0] == len(payload) - 1:
        w.send_msg(tag, payload[5:])
    else:
        w.send_msg(tag, payload)


def _drain_ready(w: RawPgWire) -> list[tuple[str, bytes]]:
    raw = w.read_until_ready()
    msgs = raw[0] if isinstance(raw, tuple) and len(raw) == 2 and isinstance(raw[0], list) else list(raw)
    return [(_tag(t), b) for t, b in msgs]


def _read_msg(w: RawPgWire) -> tuple[str, bytes]:
    t, b = w.read_msg()
    return _tag(t), b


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
    assert any(t == "Z" and b == b"I" for t, b in msgs), msgs
    return w


def _seed_table(h: Pg16Harness, conn) -> None:
    h.exec_cmd(conn, f"DROP TABLE IF EXISTS {TABLE}")
    h.exec_cmd(conn, f"CREATE TABLE {TABLE} (id integer PRIMARY KEY, v integer NOT NULL)")
    h.exec_cmd(conn, f"INSERT INTO {TABLE} VALUES (1, 10), (2, 20)")


def _run_libpq_suite(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)

    # Prepare, describe prepared, execute prepared via real libpq API
    stmt = "s_ext_015"
    sql = f"SELECT id, v FROM {TABLE} WHERE id = $1"
    prep_res = h.pq.prepare(conn_a, stmt, sql, [23])
    prep_out = observe(h.pq, prep_res) if not isinstance(prep_res, dict) else prep_res
    assert prep_out["status"] == 1, prep_out  # PGRES_COMMAND_OK

    desc_res = h.pq.describe_prepared(conn_a, stmt)
    desc_out = observe(h.pq, desc_res) if not isinstance(desc_res, dict) else desc_res
    assert desc_out["status"] == 1, desc_out
    assert len(desc_out.get("fields", [])) == 2, desc_out

    exec_res = h.pq.exec_prepared(conn_a, stmt, ["1"], None, [0], 0)
    exec_out = observe(h.pq, exec_res)
    assert exec_out["status"] == 2, exec_out
    assert exec_out["rows_text"] == [["1", "10"]], exec_out
    assert exec_out["command"] == "SELECT 1", exec_out
    assert h.pq.transaction_status(conn_a) == 0

    # B readback confirms baseline
    b_out = h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")
    assert len(b_out["rows"]) == 2

    h.record(
        {
            "case": "extended_libpq_prepare_describe_exec",
            "side": side,
            "protocol": proto_label,
            "command": exec_out["command"],
            "fields": len(desc_out.get("fields", [])),
            "txn_status": h.pq.transaction_status(conn_a),
        }
    )


def _run_wire_suite(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    w = _open_raw(h, database, proto_int)
    try:
        # 1. Full P/B/D/E/H/S sequence with Flush observable BEFORE Sync
        _send_built(w, b"P", w.build_parse("s1", f"SELECT id FROM {TABLE} WHERE id = $1", [23]))
        _send_built(w, b"D", w.build_describe("S", "s1"))
        _send_built(w, b"B", w.build_bind("p1", "s1", [0], [b"1"], [0]))
        _send_built(w, b"D", w.build_describe("P", "p1"))
        _send_built(w, b"E", w.build_execute("p1", 0))
        w.send_msg(b"H", b"")

        # Read exact 7 messages flushed before Sync (Flush has NO dedicated reply; Execute has NO T or Z)
        pre_sync = [_read_msg(w) for _ in range(7)]
        pre_tags = [t for t, _ in pre_sync]
        assert pre_tags == ["1", "t", "T", "2", "T", "D", "C"], (proto_label, pre_tags)
        param_oids = w.parse_param_desc(pre_sync[1][1])
        assert list(param_oids) == [23], param_oids
        row = w.parse_data_row(pre_sync[5][1])
        assert row == [b"1"], row
        assert pre_sync[6][1].rstrip(b"\x00") == b"SELECT 1"

        # Now send Sync -> single Z(I)
        w.send_msg(b"S", b"")
        post_sync = _drain_ready(w)
        assert post_sync == [("Z", b"I")], post_sync

        h.record(
            {
                "case": "extended_full_p_d_b_d_e_h_s",
                "side": "native_wire",
                "protocol": proto_label,
                "pre_sync_tags": pre_tags,
                "param_oids": list(param_oids),
                "post_sync_tags": [t for t, _ in post_sync],
            }
        )

        # 2. DML statement: statement Describe -> t + n (NoData); portal Describe -> n (no t)
        _send_built(w, b"P", w.build_parse("s_upd", f"UPDATE {TABLE} SET v = $2 WHERE id = $1", [23, 23]))
        _send_built(w, b"D", w.build_describe("S", "s_upd"))
        _send_built(w, b"B", w.build_bind("p_upd", "s_upd", [0, 0], [b"2", b"22"], []))
        _send_built(w, b"D", w.build_describe("P", "p_upd"))
        _send_built(w, b"E", w.build_execute("p_upd", 0))
        w.send_msg(b"S", b"")
        upd_msgs = _drain_ready(w)
        upd_tags = [t for t, _ in upd_msgs]
        assert upd_tags == ["1", "t", "n", "2", "n", "C", "Z"], (proto_label, upd_tags)
        assert upd_msgs[-2][1].rstrip(b"\x00") == b"UPDATE 1"
        assert upd_msgs[-1][1] == b"I"
        h.exec_cmd(conn_b, f"UPDATE {TABLE} SET v = 20 WHERE id = 2")

        # 3. Empty Parse -> Bind -> Describe -> Execute -> Sync (1/2/n/I/Z or recorded gap)
        _send_built(w, b"P", w.build_parse("s_empty", "", []))
        _send_built(w, b"B", w.build_bind("p_empty", "s_empty", [], [], []))
        _send_built(w, b"D", w.build_describe("P", "p_empty"))
        _send_built(w, b"E", w.build_execute("p_empty", 0))
        w.send_msg(b"S", b"")
        empty_msgs = _drain_ready(w)
        empty_tags = [t for t, _ in empty_msgs]
        assert empty_msgs[-1] == ("Z", b"I"), empty_msgs
        if "E" in empty_tags:
            ef = w.parse_error_fields(next(b for t, b in empty_msgs if t == "E"))
            h.record(
                {
                    "case": "extended_empty_parse",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "tags": empty_tags,
                    "rejected_sqlstate": ef.get("C"),
                }
            )
        else:
            assert empty_tags == ["1", "2", "n", "I", "Z"], (proto_label, empty_tags)
            h.record(
                {
                    "case": "extended_empty_parse",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "tags": empty_tags,
                    "rejected_sqlstate": None,
                }
            )

        # 4. Multi-statement Parse must be rejected (no ParseComplete '1') and recover on Sync
        _send_built(w, b"P", w.build_parse("s_multi", "SELECT 1; SELECT 2", []))
        w.send_msg(b"S", b"")
        multi_msgs = _drain_ready(w)
        multi_tags = [t for t, _ in multi_msgs]
        assert "1" not in multi_tags, multi_tags
        assert multi_tags == ["E", "Z"], multi_tags
        multi_err = w.parse_error_fields(multi_msgs[0][1])
        assert multi_err.get("C") in ("42601", "0A000"), multi_err
        assert multi_msgs[-1][1] == b"I"

        # Recovery check
        w.send_msg(b"Q", b"SELECT 1\x00")
        rec_msgs = _drain_ready(w)
        assert [t for t, _ in rec_msgs] == ["T", "D", "C", "Z"], rec_msgs

        h.record(
            {
                "case": "extended_multi_stmt_parse_rejected",
                "side": "native_wire",
                "protocol": proto_label,
                "sqlstate": multi_err.get("C"),
                "recovered": True,
            }
        )
    finally:
        _close_raw(w)


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_015", port, database) as h:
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
