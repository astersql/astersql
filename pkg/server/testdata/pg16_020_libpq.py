# Copyright 2026 AsterSQL.
"""Task 20 (QUERY-UNNAMED): Unnamed Parse/Bind replacement, Q destroys unnamed while preserving named objects."""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_020"
PROTOCOLS = (("3.0", 0x00030000), ("3.2", 0x00030002))


def _tag(t: bytes) -> str:
    return t.decode("ascii")


def _drain_ready(w: RawPgWire) -> list[tuple[str, bytes]]:
    return [(_tag(t), b) for t, b in w.read_until_ready()]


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


def _run_wire_unnamed(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    with _open_raw(h, database, proto_int) as w:
        try:
            # 1. Unnamed Parse replacement inside explicit transaction
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"P", w.build_parse("", f"SELECT id FROM {TABLE} ORDER BY id", []))
            w.send_msg(b"B", w.build_bind("", "", [], [], []))
            # Replace unnamed statement with a different projection
            w.send_msg(b"P", w.build_parse("", f"SELECT v FROM {TABLE} ORDER BY id", []))
            w.send_msg(b"B", w.build_bind("", "", [], [], []))
            w.send_msg(b"D", w.build_describe("P", ""))
            w.send_msg(b"E", w.build_execute("", 0))
            w.send_msg(b"S", b"")
            msgs = _drain_ready(w)
            assert [t for t, _ in msgs] == ["1", "2", "1", "2", "T", "D", "D", "C", "Z"], msgs
            rows = [[c.decode() for c in w.parse_data_row(b)] for t, b in msgs if t == "D"]
            assert rows == [["10"], ["20"]], rows
            assert msgs[-1][1] == b"T"
            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            # 2. Unnamed Bind replacement (re-binding "" to a different named statement)
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")
            w.send_msg(b"P", w.build_parse("s_one", f"SELECT id FROM {TABLE} WHERE id = 1", []))
            w.send_msg(b"P", w.build_parse("s_two", f"SELECT id FROM {TABLE} WHERE id = 2", []))
            w.send_msg(b"B", w.build_bind("", "s_one", [], [], []))
            w.send_msg(b"B", w.build_bind("", "s_two", [], [], []))
            w.send_msg(b"E", w.build_execute("", 0))
            w.send_msg(b"S", b"")
            msgs2 = _drain_ready(w)
            assert [t for t, _ in msgs2] == ["1", "1", "2", "2", "D", "C", "Z"], msgs2
            assert w.parse_data_row(msgs2[4][1]) == [b"2"]
            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            # 3. Simple Q destroys unnamed statement (verified in isolated error round)
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")
            w.send_msg(b"P", w.build_parse("", f"SELECT id FROM {TABLE} ORDER BY id", []))
            w.send_msg(b"B", w.build_bind("", "", [], [], []))
            w.send_msg(b"S", b"")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"Q", b"SELECT 1\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"D", w.build_describe("S", ""))
            w.send_msg(b"S", b"")
            err_s = _drain_ready(w)
            assert [t for t, _ in err_s] == ["E", "Z"], err_s
            assert err_s[-1][1] == b"E"
            code_s = w.parse_error_fields(err_s[0][1]).get("C")
            assert code_s == "26000", code_s
            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            # 4. Simple Q destroys unnamed portal (verified in isolated error round)
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")
            w.send_msg(b"P", w.build_parse("", f"SELECT id FROM {TABLE} ORDER BY id", []))
            w.send_msg(b"B", w.build_bind("", "", [], [], []))
            w.send_msg(b"S", b"")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"Q", b"SELECT 1\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"D", w.build_describe("P", ""))
            w.send_msg(b"S", b"")
            err_p = _drain_ready(w)
            assert [t for t, _ in err_p] == ["E", "Z"], err_p
            assert err_p[-1][1] == b"E"
            code_p = w.parse_error_fields(err_p[0][1]).get("C")
            assert code_p == "34000", code_p
            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            # 5. Simple Q preserves named statement AND active explicit-txn named portal
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")
            w.send_msg(b"P", w.build_parse("s_keep", f"SELECT id, v FROM {TABLE} ORDER BY id", []))
            w.send_msg(b"B", w.build_bind("p_keep", "s_keep", [], [], []))
            w.send_msg(b"P", w.build_parse("", "SELECT 99", []))
            w.send_msg(b"B", w.build_bind("", "", [], [], []))
            w.send_msg(b"S", b"")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"Q", b"SELECT 1\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"D", w.build_describe("S", "s_keep"))
            w.send_msg(b"E", w.build_execute("p_keep", 0))
            w.send_msg(b"S", b"")
            keep_msgs = _drain_ready(w)
            assert [t for t, _ in keep_msgs] == ["t", "T", "D", "D", "C", "Z"], keep_msgs
            keep_rows = [[c.decode() for c in w.parse_data_row(b)] for t, b in keep_msgs if t == "D"]
            assert keep_rows == [["1", "10"], ["2", "20"]], keep_rows
            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            # Clean recovery check
            w.send_msg(b"Q", b"SELECT 1\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            h.record(
                {
                    "case": "unnamed_replace_and_q_lifecycle",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "unnamed_stmt_after_q": code_s,
                    "unnamed_portal_after_q": code_p,
                    "named_preserved_after_q": True,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_unnamed(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    prep = observe(h.pq, h.pq.prepare(conn_a, "s_named_020", f"SELECT id, v FROM {TABLE} WHERE id = $1", [23]))
    assert prep["status"] == 1, prep

    # exec_params uses unnamed statement/portal; simple Q destroys unnamed while keeping s_named_020
    ep = observe(h.pq, h.pq.exec_params(conn_a, f"SELECT v FROM {TABLE} WHERE id = $1", [23], ["1"], None, [0], 0))
    assert ep["status"] == 2 and ep["rows_text"] == [["10"]], ep

    q_out = h.exec_ok(conn_a, "SELECT 1")
    assert q_out["rows_text"] == [["1"]]

    # Named statement still works after Q
    named = observe(h.pq, h.pq.exec_prepared(conn_a, "s_named_020", ["2"], None, [0], 0))
    assert named["status"] == 2 and named["rows_text"] == [["2", "20"]], named
    assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [["1", "10"], ["2", "20"]]

    h.record({"case": "unnamed_libpq_interleaved", "side": side, "protocol": proto_label, "named_ok": True})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_020", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_unnamed(h, "native", conn_a, conn_b, proto_label)
            _run_wire_unnamed(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_unnamed(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
