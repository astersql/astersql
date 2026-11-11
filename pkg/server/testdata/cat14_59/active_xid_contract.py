# Copyright 2026 AsterSQL.
"""Check active-XID lock release and age(xid) on an isolated PG18 reference."""
import argparse
import os
from pathlib import Path
import runpy
import signal


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pg-bin", type=Path, required=True)
    args = parser.parse_args()
    here = Path(__file__).resolve().parent
    contract = runpy.run_path(str(here / "xid_contract.py"))
    libdir = contract["command"](args.pg_bin / "pg_config", "--libdir")
    os.environ.setdefault("PG_LIBPQ_LIBRARY", str(Path(libdir) / ("libpq.dylib" if os.uname().sysname == "Darwin" else "libpq.so")))
    lib = runpy.run_path(str(here.parent / "cat14_50/libpq.py"))
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lib["interrupted"])
    with contract["reference_cluster"](args.pg_bin, lib["record"]) as (endpoint, version):
        with lib["connection"](*endpoint, "postgres", "root") as writer, lib["connection"](*endpoint, "postgres", "root") as reader:
            lib["ddl"](writer, "BEGIN", "T")
            xid = int(lib["query"](writer, "SELECT txid_current()", state="T")[1][0][0])
            reply = lib["query"](reader, f"SELECT age('{xid}'::xid), age('0'::xid), age('1'::xid), age('2'::xid), age(NULL::xid)")
            assert reply[1] == [[b"1", b"2147483647", b"2147483647", b"2147483647", None]], reply
            assert all(field[1:4] == (23, 4, -1) for field in reply[0]), reply
            reply = lib["query"](writer, "SELECT age('3'::xid), age('4294967295'::xid), age(NULL::xid)", state="T")
            assert reply[1] == [[str(xid - 3).encode(), str(xid + 1).encode(), None]], reply
            assert lib["query"](reader, "SELECT '-1'::xid")[1] == [[b"4294967295"]]
            lib["query"](reader, "SELECT '4294967296'::xid", expected=lib["FATAL_ERROR"], code="22003")
            assert int(lib["query"](reader, contract["LOCKS"])[1][0][0]) == xid
            lib["observe"](writer, lib["execute"](writer, b"SELECT 1/0"), "PQexec", "SELECT 1/0", expected=lib["FATAL_ERROR"], code="22012", state="E")
            assert lib["query"](reader, contract["LOCKS"])[1] == []
            lib["ddl"](writer, "ROLLBACK")
            lib["record"](batch5_reference=version, xid=xid, error_releases_lock=True, scenarios=1)


if __name__ == "__main__":
    main()
