# Copyright 2026 AsterSQL.
"""Task 21 (QUERY-END): Explicit T Sync preserves portals; COMMIT/ROLLBACK & implicit Sync release portals while keeping statements."""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pg16_libpq_common import Pg16Harness, RawPgWire, main_args, observe

TABLE = "public.wire_query_probe_021"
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


def _run_wire_end(h: Pg16Harness, database: str, conn_b, proto_label: str, proto_int: int) -> None:
    _seed_table(h, conn_b)
    with _open_raw(h, database, proto_int) as w:
        try:
            # Prepare reusable statement
            w.send_msg(b"P", w.build_parse("s_end", f"SELECT id, v FROM {TABLE} ORDER BY id", []))
            w.send_msg(b"S", b"")
            assert [t for t, _ in _drain_ready(w)] == ["1", "Z"]

            # 1. Explicit T Sync preserves suspended portal
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")

            w.send_msg(b"B", w.build_bind("p_sync", "s_end", [], [], []))
            w.send_msg(b"E", w.build_execute("p_sync", 1))
            w.send_msg(b"S", b"")
            m1 = _drain_ready(w)
            assert [t for t, _ in m1] == ["2", "D", "s", "Z"], m1
            assert w.parse_data_row(m1[1][1]) == [b"1", b"10"]
            assert m1[-1][1] == b"T"

            # Portal still alive after Sync in T; resume to completion
            w.send_msg(b"D", w.build_describe("P", "p_sync"))
            w.send_msg(b"E", w.build_execute("p_sync", 0))
            w.send_msg(b"S", b"")
            m2 = _drain_ready(w)
            assert [t for t, _ in m2] == ["T", "D", "C", "Z"], m2
            assert w.parse_data_row(m2[1][1]) == [b"2", b"20"]
            assert m2[-1][1] == b"T"

            # 2. COMMIT releases portal, statement stays re-bindable
            w.send_msg(b"B", w.build_bind("p_commit", "s_end", [], [], []))
            w.send_msg(b"S", b"")
            assert [t for t, _ in _drain_ready(w)] == ["2", "Z"]

            w.send_msg(b"Q", b"COMMIT\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            w.send_msg(b"D", w.build_describe("P", "p_commit"))
            w.send_msg(b"S", b"")
            after_commit = _drain_ready(w)
            assert [t for t, _ in after_commit] == ["E", "Z"], after_commit
            assert after_commit[-1][1] == b"I"
            commit_code = w.parse_error_fields(after_commit[0][1]).get("C")
            assert commit_code == "34000", commit_code

            # Re-bind s_end after COMMIT
            w.send_msg(b"B", w.build_bind("p_after_commit", "s_end", [], [], []))
            w.send_msg(b"E", w.build_execute("p_after_commit", 0))
            w.send_msg(b"S", b"")
            rebind_c = _drain_ready(w)
            assert [t for t, _ in rebind_c] == ["2", "D", "D", "C", "Z"], rebind_c
            assert rebind_c[-1][1] == b"I"

            # 3. ROLLBACK releases portal, statement stays re-bindable
            w.send_msg(b"Q", b"BEGIN\x00")
            assert _drain_ready(w)[-1] == ("Z", b"T")
            w.send_msg(b"B", w.build_bind("p_rb", "s_end", [], [], []))
            w.send_msg(b"S", b"")
            assert [t for t, _ in _drain_ready(w)] == ["2", "Z"]

            w.send_msg(b"Q", b"ROLLBACK\x00")
            assert _drain_ready(w)[-1] == ("Z", b"I")

            w.send_msg(b"D", w.build_describe("P", "p_rb"))
            w.send_msg(b"S", b"")
            after_rb = _drain_ready(w)
            assert [t for t, _ in after_rb] == ["E", "Z"], after_rb
            assert after_rb[-1][1] == b"I"
            rb_code = w.parse_error_fields(after_rb[0][1]).get("C")
            assert rb_code == "34000", rb_code

            # Re-bind s_end after ROLLBACK
            w.send_msg(b"B", w.build_bind("p_after_rb", "s_end", [], [], []))
            w.send_msg(b"E", w.build_execute("p_after_rb", 0))
            w.send_msg(b"S", b"")
            rebind_rb = _drain_ready(w)
            assert [t for t, _ in rebind_rb] == ["2", "D", "D", "C", "Z"], rebind_rb
            assert rebind_rb[-1][1] == b"I"

            # 4. Implicit (no-BEGIN) suspended portal is released on terminating Sync
            w.send_msg(b"B", w.build_bind("p_imp", "s_end", [], [], []))
            w.send_msg(b"E", w.build_execute("p_imp", 1))
            w.send_msg(b"S", b"")
            imp_msgs = _drain_ready(w)
            assert [t for t, _ in imp_msgs] == ["2", "D", "s", "Z"], imp_msgs
            assert imp_msgs[-1][1] == b"I"

            w.send_msg(b"D", w.build_describe("P", "p_imp"))
            w.send_msg(b"S", b"")
            after_imp = _drain_ready(w)
            assert [t for t, _ in after_imp] == ["E", "Z"], after_imp
            assert after_imp[-1][1] == b"I"
            imp_code = w.parse_error_fields(after_imp[0][1]).get("C")
            assert imp_code == "34000", imp_code

            # B still sees baseline
            assert h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"] == [
                ["1", "10"],
                ["2", "20"],
            ]

            h.record(
                {
                    "case": "txn_end_portal_release",
                    "side": "native_wire",
                    "protocol": proto_label,
                    "sync_in_t_preserved": True,
                    "after_commit_sqlstate": commit_code,
                    "after_rollback_sqlstate": rb_code,
                    "after_implicit_sync_sqlstate": imp_code,
                    "stmt_rebindable": True,
                }
            )
        finally:
            try:
                w.send_msg(b"X", b"")
            except Exception:
                pass


def _run_libpq_end(h: Pg16Harness, side: str, conn_a, conn_b, proto_label: str) -> None:
    _seed_table(h, conn_a)
    prep = observe(h.pq, h.pq.prepare(conn_a, "s_end_libpq", f"SELECT id, v FROM {TABLE} ORDER BY id", []))
    assert prep["status"] == 1, prep

    for end_cmd in ("COMMIT", "ROLLBACK"):
        h.exec_cmd(conn_a, "BEGIN")
        r1 = observe(h.pq, h.pq.exec_prepared(conn_a, "s_end_libpq", [], None, [], 0))
        assert r1["status"] == 2 and len(r1["rows_text"]) == 2, r1
        h.exec_cmd(conn_a, end_cmd)
        assert h.pq.transaction_status(conn_a) == 0
        r2 = observe(h.pq, h.pq.exec_prepared(conn_a, "s_end_libpq", [], None, [], 0))
        assert r2["status"] == 2 and len(r2["rows_text"]) == 2, r2

    assert len(h.exec_ok(conn_b, f"SELECT id, v FROM {TABLE} ORDER BY id")["rows_text"]) == 2
    h.record({"case": "txn_end_libpq_stmt_survives", "side": side, "protocol": proto_label})


def main() -> None:
    port, database = main_args()
    with Pg16Harness("pg16_021", port, database) as h:
        h.add_cleanup(f"DROP TABLE IF EXISTS {TABLE}")
        for proto_label, proto_int in PROTOCOLS:
            extra = {"min_protocol_version": proto_label, "max_protocol_version": proto_label}
            conn_a = h.open_native(database=database, extra_params=extra)
            conn_b = h.open_native(database=database, extra_params=extra)
            _run_libpq_end(h, "native", conn_a, conn_b, proto_label)
            _run_wire_end(h, database, conn_b, proto_label, proto_int)

            ref_a = h.open_reference(extra_params=extra)
            if ref_a is not None:
                ref_b = h.open_reference(extra_params=extra)
                _run_libpq_end(h, "reference", ref_a, ref_b, proto_label)
                h.exec_cmd(ref_a, f"DROP TABLE IF EXISTS {TABLE}")


if __name__ == "__main__":
    main()
