# Copyright 2026 AsterSQL.
"""Replay DataGrip's transaction probes alongside concurrent schema changes."""
import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import signal
import subprocess
import tempfile
import time

HERE = Path(__file__).resolve().parent
REQUESTS = json.loads((HERE.parent / "cat14_58/requests.json").read_text())["requests"]
LOCKS, CURRENT = (REQUESTS[index]["sql"] for index in (5, 6))
SCHEMA_A, SCHEMA_B, DISCONNECTED = "dg59_a", "dg59_b", "dg59_disconnected"
SCHEMAS = (
    "SELECT oid, xmin FROM pg_catalog.pg_namespace "
    f"WHERE nspname IN ('{SCHEMA_A}', '{SCHEMA_B}', '{DISCONNECTED}') ORDER BY nspname"
)
PUBLIC_XMIN = "SELECT xmin FROM pg_catalog.pg_namespace WHERE nspname = 'public'"
OID_FIELD = ("oid", 26, 4, -1, 2615, 1)
XID_FIELD = ("xmin", 28, 4, -1, 2615, -2)
LEGACY_XMIN = ("xmin", 20, 8, -1, 0, 0)
XID_LIMIT = 1 << 32
REFERENCE_VERSIONS = {"18.4": 180004, "18.6": 180006}


class Probe:
    def __init__(self, lib, aster):
        self.lib = lib
        self.aster = aster
        self.differences = set()
        self.query = lib["query"]
        self.ddl = lib["ddl"]
        self.exec_params = lib["api"](
            "PQexecParams", lib["p"], lib["p"], lib["s"], lib["i"],
            *[lib["c"].POINTER(lib[t]) for t in ("u", "s", "i", "i")], lib["i"]
        )

    def difference(self, name, **values):
        assert self.aster, (name, values)
        self.differences.add(name)
        self.lib["record"](difference=name, **values)

    def xmin(self, reader, sql, fields, expected_rows=None):
        text = self.query(reader, sql)
        columns, rows, _ = text
        if columns != [(*field, 0) for field in fields]:
            legacy = (*fields[:-1], LEGACY_XMIN)
            self.lib["check_description"](text, [(*field, 0) for field in legacy])
            assert all(row[-1] is None for row in rows), rows
            self.difference("xmin lacks xid/28", fields=columns)
            fields = legacy
        else:
            assert all(row[-1] is not None and 0 < int(row[-1]) < XID_LIMIT
                       for row in rows), rows
        if expected_rows is not None:
            assert rows == expected_rows, (rows, expected_rows)
        binary = self.lib["observe"](
            reader, self.exec_params(reader, sql.encode(), 0, None, None, None, None, 1),
            "PQexecParams", sql, expected=self.lib["TUPLES_OK"], result_format=1,
        )
        self.lib["check"](
            binary, [(*field, 1) for field in fields],
            [[None if cell is None else int(cell).to_bytes(field[2], "big")
              for cell, field in zip(row, fields, strict=True)] for row in rows],
        )
        return rows

    def schemas(self, reader, expected=None):
        return self.xmin(reader, SCHEMAS, (OID_FIELD, XID_FIELD), expected)

    def locks(self, reader):
        reply = self.query(reader, LOCKS)
        self.lib["check_description"](reply, [("transaction_id", 20, 8, -1, 0, 0, 0)])
        if not reply[1]:
            return None
        [[value]] = reply[1]
        return int(value)

    def current(self, writer):
        reply = self.query(writer, CURRENT, state="T")
        self.lib["check_description"](reply, [("current_txid", 20, 8, -1, 0, 0, 0)])
        [[value]] = reply[1]
        xid = int(value)
        assert 0 <= xid < XID_LIMIT, xid
        return xid

    def active(self, reader, xid):
        lock = self.locks(reader)
        if lock == xid:
            assert xid > 0
        else:
            assert lock is not None and lock >= XID_LIMIT, (lock, xid)
            self.difference("lock and current transaction use different IDs", lock=lock, current=xid)
        return lock

    def commit_newer(self, other, reader, oldest):
        self.ddl(other, "BEGIN", "T")
        newer = self.current(other)
        lock = self.active(reader, oldest)
        # On the legacy path the low 32 bits of a TSO can wrap between BEGINs.
        if lock == oldest:
            assert newer > oldest, (newer, oldest)
        self.ddl(other, "COMMIT")
        assert self.locks(reader) == lock
        return newer

    def create_first_schema(self, writer):
        sql = f"CREATE SCHEMA {SCHEMA_A}"
        result = self.lib["execute"](writer, sql.encode())
        if result and self.aster and self.lib["status"](result) == self.lib["FATAL_ERROR"]:
            self.lib["observe"](
                writer, result, "PQexec", sql, expected=self.lib["FATAL_ERROR"],
                code="0A000", state="E",
            )
            self.difference("CREATE SCHEMA rejected inside BEGIN", sqlstate="0A000", ready="E")
            return False
        self.lib["observe"](
            writer, result, "PQexec", sql, expected=self.lib["COMMAND_OK"], state="T",
        )
        return True

    def privilege(self, reader, role, allowed):
        sql = f"SELECT has_schema_privilege('{role}', '{SCHEMA_A}', 'USAGE')"
        assert self.query(reader, sql)[1] == [[b"t" if allowed else b"f"]]

    def workflow(self, writer, other, reader, role):
        assert self.query(reader, "SELECT current_user")[1] == [[role.encode()]]
        assert self.xmin(reader, PUBLIC_XMIN, (XID_FIELD,)) != []
        self.schemas(reader, [])
        assert self.locks(reader) is None
        self.ddl(writer, "BEGIN", "T")
        created = self.current(writer)
        assert self.current(writer) == created
        self.active(reader, created)

        if not self.create_first_schema(writer):
            self.schemas(reader, [])
            newer = self.commit_newer(other, reader, created)
            self.query(writer, "SELECT 1", expected=self.lib["FATAL_ERROR"],
                       state="E", code="25P02")
            self.ddl(writer, "ROLLBACK")
            assert self.query(writer, "SELECT 1")[1] == [[b"1"]]
            assert self.locks(reader) is None
            self.schemas(reader, [])
            self.lib["record"](
                phase="transactional schema assertions unavailable", newer_committed=newer,
                blocked_by="CREATE SCHEMA 0A000",
            )
            return [], False

        self.ddl(writer, f"CREATE SCHEMA {SCHEMA_B}", "T")
        self.schemas(reader, [])
        assert self.active(reader, created) == created
        self.ddl(writer, "COMMIT")
        first = self.schemas(reader)
        [[oid_a, xmin_a], [oid_b, xmin_b]] = first
        assert 0 < int(oid_a) < XID_LIMIT and 0 < int(oid_b) < XID_LIMIT and oid_a != oid_b
        assert int(xmin_a) == int(xmin_b) == created
        self.privilege(reader, role, False)

        self.ddl(writer, "BEGIN", "T")
        granted = self.current(writer)
        assert granted > created
        self.ddl(writer, f"GRANT USAGE ON SCHEMA {SCHEMA_A} TO {role}", "T")
        self.schemas(reader, first)
        self.privilege(reader, role, False)
        newer = self.commit_newer(other, reader, granted)
        self.schemas(reader, first)
        self.ddl(writer, "COMMIT")
        after = [[oid_a, str(granted).encode()], first[1]]
        self.schemas(reader, after)
        self.privilege(reader, role, True)

        self.ddl(writer, "BEGIN", "T")
        revoked = self.current(writer)
        assert revoked > newer
        self.ddl(writer, f"REVOKE USAGE ON SCHEMA {SCHEMA_A} FROM {role}", "T")
        self.schemas(reader, after)
        self.privilege(reader, role, True)
        self.ddl(writer, "ROLLBACK")
        self.schemas(reader, after)
        self.privilege(reader, role, True)
        assert self.locks(reader) is None
        self.lib["record"](phase="transactional schema", created=created, granted=granted,
                           newer_committed=newer, rolled_back=revoked)
        return after, True

    def run(self, args):
        connect = self.lib["connection"]
        # The database belongs to the two root writers. The reader has only CONNECT.
        with connect(*args.writer, args.boot_db, "root") as admin:
            self.ddl(admin, f"CREATE ROLE {args.reader_role} LOGIN")
            self.ddl(admin, f"CREATE DATABASE {args.database}")
            self.ddl(admin, f"ALTER DATABASE {args.database} OWNER TO root")
            self.ddl(admin, f"GRANT CONNECT ON DATABASE {args.database} TO {args.reader_role}")
        with connect(*args.reader, args.database, args.reader_role) as reader:
            with (connect(*args.writer, args.database, "root") as writer,
                  connect(*args.other_writer, args.database, "root") as other):
                rows, transactional_ddl = self.workflow(writer, other, reader, args.reader_role)
            # Reopen one writer after the concurrent scenario, keeping at most three
            # fixture sessions. Leaving this connection open in T until PQfinish
            # exercises the server's disconnect cleanup without issuing ROLLBACK.
            with connect(*args.writer, args.database, "root") as writer:
                self.ddl(writer, "BEGIN", "T")
                disconnected = self.current(writer)
                if transactional_ddl:
                    self.ddl(writer, f"CREATE SCHEMA {DISCONNECTED}", "T")
                self.active(reader, disconnected)
            deadline = time.monotonic() + 5
            while self.locks(reader) is not None:
                assert time.monotonic() < deadline, "disconnected writer still holds a transaction lock"
                time.sleep(0.05)
            self.schemas(reader, rows)
            self.lib["record"](phase="disconnect cleanup", disconnected=disconnected)
        strict = not self.aster or os.environ.get("CAT14_59_STRICT") == "1"
        self.lib["record"](scenario="three-connection xid contract", strict=strict,
                           differences=sorted(self.differences))
        assert not strict or not self.differences, sorted(self.differences)


def command(*args):
    return subprocess.run(args, check=True, timeout=30, capture_output=True, text=True).stdout.strip()


@contextmanager
def reference_cluster(bin_dir, record):
    postgres = bin_dir / "postgres"
    release = command(postgres, "--version").removeprefix("postgres (PostgreSQL) ").split()[0]
    assert release in REFERENCE_VERSIONS, release
    record(reference_release=release, postgres_sha256=hashlib.sha256(postgres.read_bytes()).hexdigest(),
           build=command(bin_dir / "pg_config", "--version", "--configure", "--cc", "--cflags"))
    # Unix-only private socket, with a short path for macOS's sockaddr_un limit.
    with tempfile.TemporaryDirectory(prefix="dg59.", dir="/tmp") as socket:
        data = Path(socket) / "data"
        command(bin_dir / "initdb", "-D", data, "-U", "root", "-E", "UTF8", "--no-locale",
                "--auth-local=trust", "--auth-host=reject")
        with (Path(socket) / "postgres.log").open("w+") as log:
            with subprocess.Popen([postgres, "-D", data, "-h", "", "-k", socket, "-p", "5432"],
                                  stdout=log, stderr=subprocess.STDOUT) as server:
                try:
                    deadline = time.monotonic() + 15
                    while not Path(socket, ".s.PGSQL.5432").exists():
                        if server.poll() is not None or time.monotonic() >= deadline:
                            log.seek(0)
                            raise RuntimeError(log.read())
                        time.sleep(0.05)
                    # The socket can exist briefly before PostgreSQL accepts logins.
                    while subprocess.run(
                        [bin_dir / "pg_isready", "-q", "-h", socket, "-p", "5432", "-U", "root"],
                        timeout=5,
                    ).returncode != 0:
                        assert server.poll() is None and time.monotonic() < deadline
                        time.sleep(0.05)
                    yield (socket, "5432"), REFERENCE_VERSIONS[release]
                finally:
                    if server.poll() is None:
                        server.send_signal(signal.SIGINT)  # fast shutdown
                        try:
                            server.wait(timeout=15)
                        except subprocess.TimeoutExpired:
                            server.send_signal(signal.SIGQUIT)  # immediate shutdown
                            raise


def identifier(value):
    if not re.fullmatch("[a-z_][a-z0-9_]{0,62}", value):
        raise argparse.ArgumentTypeError("fixture names must be lowercase SQL identifiers")
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--side", required=True, choices=("postgresql", "astersql"))
    parser.add_argument("--pg-bin", type=Path)
    for endpoint in ("writer", "other-writer", "reader"):
        parser.add_argument(f"--{endpoint}", nargs=2, metavar=("HOST", "PORT"))
    parser.add_argument("--boot-db", type=identifier)
    parser.add_argument("--database", type=identifier, default="cat14_59_xid")
    parser.add_argument("--reader-role", type=identifier, default="cat14_59_reader")
    args = parser.parse_args()
    if args.side == "postgresql":
        if not args.pg_bin:
            parser.error("--pg-bin is required for PostgreSQL")
        if "PG_LIBPQ_LIBRARY" not in os.environ:
            libdir = Path(command(args.pg_bin / "pg_config", "--libdir"))
            extension = "dylib" if os.uname().sysname == "Darwin" else "so"
            os.environ["PG_LIBPQ_LIBRARY"] = str(libdir / f"libpq.{extension}")
    elif not all((args.writer, args.other_writer, args.reader, args.boot_db)):
        parser.error("AsterSQL requires three endpoints and --boot-db")

    lib = runpy.run_path(str(HERE.parent / "cat14_50/libpq.py"))
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lib["interrupted"])
    version = lib["lib_version"]()
    assert 180000 <= version < 190000, version
    lib["record"](side=args.side, libpq=version, library=os.path.realpath(lib["library"]))
    probe = Probe(lib, aster=args.side == "astersql")
    if probe.aster:
        probe.run(args)
    else:
        with reference_cluster(args.pg_bin, lib["record"]) as (endpoint, expected_version):
            args.writer = args.other_writer = args.reader = endpoint
            args.boot_db = "postgres"
            with lib["connection"](*endpoint, args.boot_db, "root") as admin:
                assert lib["server_version"](admin) == expected_version
                assert probe.query(admin, "SHOW server_version_num")[1] == [[str(expected_version).encode()]]
                assert probe.query(admin, "SHOW server_encoding")[1] == [[b"UTF8"]]
                probe.query(admin, "SELECT version()")
            lib["record"](reference_server_version_num=expected_version)
            probe.run(args)


if __name__ == "__main__":
    main()
