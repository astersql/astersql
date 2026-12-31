# Copyright 2026 AsterSQL.
"""Task 5 (START-ENCODING): client_encoding UTF8/UTF-8 normalization, capability/invalid reject, codec fidelity."""
from __future__ import annotations

from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pg16_libpq_common as common


def _assert_utf8(h: common.Pg16Harness, conn: object) -> None:
    assert h.pq.parameter_status(conn, "client_encoding") == "UTF8"
    assert h.exec_ok(conn, "SHOW client_encoding")["rows_text"] == [["UTF8"]]
    assert h.exec_ok(conn, "SELECT current_setting('client_encoding')")["rows_text"] == [
        ["UTF8"]
    ]


def _raw_startup_expect_reject(
    h: common.Pg16Harness, label: str, encoding: str
) -> dict[str, object]:
    with h.raw_native() as wire:
        wire.send_startup(
            common.PROTOCOL_VERSION_32,
            [("user", "root"), ("database", h.database), ("client_encoding", encoding)],
        )
        msgs = wire.read_until_ready()
    tags = [t.decode("latin1") for t, _ in msgs]
    assert "K" not in tags and "Z" not in tags, (label, tags)
    err = next(
        (common.parse_error_fields(body) for tag, body in msgs if tag == b"E"),
        None,
    )
    assert err is not None, (label, tags)
    entry = {"case": label, "tags": tags, "sqlstate": err.get("C")}
    h.record(entry)
    return entry


def main() -> None:
    port, database = common.main_args()
    with common.Pg16Harness("pg16_005", port, database) as h:
        pq = h.pq

        conn_b = h.open_native(extra_params={"application_name": "pg16_005_b"})
        _assert_utf8(h, conn_b)

        # 1. Raw wire startup with UTF8 and UTF-8 across 3.0 & 3.2 -> normalized "UTF8".
        for ver_label, ver in [
            ("3.0", common.PROTOCOL_VERSION_30),
            ("3.2", common.PROTOCOL_VERSION_32),
        ]:
            for enc_in in ("UTF8", "UTF-8", "utf8", "utf-8"):
                with h.raw_native() as wire:
                    wire.send_startup(
                        ver,
                        [
                            ("user", "root"),
                            ("database", database),
                            ("client_encoding", enc_in),
                        ],
                    )
                    msgs = wire.read_until_ready()
                    assert msgs and msgs[-1] == (b"Z", b"I"), (ver_label, enc_in, msgs)
                    s_vals = [
                        body[len(b"client_encoding\x00") :].rstrip(b"\x00").decode("utf-8")
                        for tag, body in msgs
                        if tag == b"S" and body.startswith(b"client_encoding\x00")
                    ]
                    assert s_vals == ["UTF8"], (ver_label, enc_in, s_vals)
                    wire.send_msg(b"X", b"")
                    h.record(
                        {
                            "case": f"startup_{ver_label}_{enc_in}",
                            "normalized": s_vals[0],
                        }
                    )

        # 2. Real libpq SHOW / current_setting / SET / RESET normalization.
        conn_a = h.open_native(extra_params={"client_encoding": "UTF-8"})
        _assert_utf8(h, conn_a)

        h.exec_cmd(conn_a, "SET client_encoding = 'UTF-8'")
        _assert_utf8(h, conn_a)

        h.exec_cmd(conn_a, "SET client_encoding = 'UTF8'")
        _assert_utf8(h, conn_a)

        h.exec_cmd(conn_a, "RESET client_encoding")
        _assert_utf8(h, conn_a)

        # 3. UTF-8 codec fidelity (simple query & extended query text/binary).
        samples = ["中文测试", "café", "rocket-🚀"]
        for idx, sample in enumerate(samples):
            out_q = h.exec_ok(conn_a, f"SELECT '{sample}'::text AS v")
            assert out_q["rows_text"] == [[sample]], (sample, out_q)
            assert out_q["rows"][0][0] == sample.encode("utf-8").hex()

            h.run_four_directions(
                conn_a,
                f"pg16_005_utf8_{idx}",
                "SELECT $1::text AS v",
                25,
                sample,
                sample.encode("utf-8"),
                sample,
                sample.encode("utf-8"),
            )

        # 4. LATIN1 capability rejection at startup and via SET (original UTF8 retained).
        _raw_startup_expect_reject(h, "startup_latin1_reject", "LATIN1")
        h.open_native(extra_params={"client_encoding": "LATIN1"}, expect_ok=False)

        err_latin1 = h.exec_err(
            conn_a, "SET client_encoding = 'LATIN1'", expected_sqlstates=("0A000", "22023")
        )
        h.record({"case": "set_latin1_reject", "sqlstate": err_latin1["errors"]["C"]})
        _assert_utf8(h, conn_a)

        # 5. Invalid encoding rejection at startup and via SET (original UTF8 retained).
        _raw_startup_expect_reject(h, "startup_invalid_encoding", "NOT_A_VALID_ENC_999")
        err_bad = h.exec_err(
            conn_a,
            "SET client_encoding = 'NOT_A_VALID_ENC_999'",
            expected_sqlstates=("22023", "0A000"),
        )
        h.record({"case": "set_invalid_encoding", "sqlstate": err_bad["errors"]["C"]})
        _assert_utf8(h, conn_a)

        # 6. Invalid UTF-8 bytes in Simple Query rejected cleanly without corrupting session.
        with h.raw_native() as wire_bad_utf8:
            wire_bad_utf8.send_startup(
                common.PROTOCOL_VERSION_32, [("user", "root"), ("database", database)]
            )
            init = wire_bad_utf8.read_until_ready()
            assert init[-1] == (b"Z", b"I")
            wire_bad_utf8.send_msg(b"Q", b"SELECT '\xff\xfe'::text\x00")
            q_bad = wire_bad_utf8.read_until_ready()
            tags_bad = [t.decode("latin1") for t, _ in q_bad]
            assert "E" in tags_bad, tags_bad
            wire_bad_utf8.send_msg(b"X", b"")
            h.record({"case": "invalid_utf8_query_bytes", "tags": tags_bad})

        # Optional PG18 reference check.
        ref = h.open_reference()
        if ref is not None:
            _assert_utf8(h, ref)
            h.close_conn(ref)

        # Connection B still UTF8 and healthy.
        _assert_utf8(h, conn_b)
        assert pq.transaction_status(conn_b) == common.PQTRANS_IDLE

    print("pg16_005_libpq: START-ENCODING verified", flush=True)


if __name__ == "__main__":
    main()
