# Copyright 2026 AsterSQL.
"""Replay DataGrip's recorded sequence-ownership request as a non-owner."""
import json
from pathlib import Path
import runpy
import struct
import sys

HERE = Path(__file__).resolve().parent
lib = runpy.run_path(str(HERE.parent / "cat14_50/libpq.py"))
connection, ddl, query, check = (lib[k] for k in ("connection", "ddl", "query", "check"))
host, port, boot, phase = sys.argv[1:]
db, owner, reader = "cat14_58_capture", "cat14_58_owner", "cat14_58_reader"
receipts = json.loads((HERE / "requests.json").read_text())
record, = (r for r in receipts["requests"] if r["target"] == "own")
sql = record["sql"]
assert record["datagrip_log"]["statement"] == "51250150"
assert record["parse_types"] == [20] and record["param_formats"] == [1]
assert record["params_hex"] == ["0000000000000898"] and record["result_formats"] == []
description = [(name, oid, size, mod, table, attr, fmt)
               for name, table, attr, oid, size, mod, fmt in record["response"]["fields"]]
binary_description = [(*field[:-1], 1) for field in description]
assert record["response"]["rows"] == [] and record["response"]["Z"] == "I"


def setup():
    with connection(host, port, boot, "root") as admin:
        for command in (f"CREATE ROLE {owner} LOGIN", f"CREATE ROLE {reader} LOGIN",
                        f"CREATE DATABASE {db}", f"ALTER DATABASE {db} OWNER TO {owner}"):
            ddl(admin, command)
    with connection(host, port, db, "root") as admin:
        ddl(admin, "ALTER SCHEMA public OWNER TO root")
        ddl(admin, f"GRANT CONNECT ON DATABASE {db} TO {reader}")
        ddl(admin, f"GRANT USAGE, CREATE ON SCHEMA public TO {owner}")
        ddl(admin, f"GRANT USAGE ON SCHEMA public TO {reader}")


def oid(conn, name):
    _, rows, _ = query(conn, f"SELECT oid FROM pg_catalog.pg_class WHERE relname='{name}'")
    (value,), = rows
    return value


def workflow():
    with (connection(host, port, db, owner) as owner_conn,
          connection(host, port, db, reader) as client):
        ddl(owner_conn, "CREATE TABLE public.dg_doc (id integer PRIMARY KEY)")
        ddl(owner_conn, "INSERT INTO public.dg_doc VALUES (58)")
        ddl(owner_conn, "CREATE SEQUENCE public.dg_doc_s")
        ddl(owner_conn, f"GRANT SELECT ON TABLE public.dg_doc TO {reader}")
        assert query(client, "SELECT id FROM public.dg_doc")[1] == [[b"58"]]
        _, namespace_rows, _ = query(
            client, "SELECT oid FROM pg_catalog.pg_namespace WHERE nspname='public'")
        (namespace,), = namespace_rows
        bound = struct.pack("!q", int(namespace))
        with lib["statement"](client, "dg_own", sql, description, (20,)):
            def execute(value=bound, parameter_format=1, result_format=0, **expect):
                return lib["run_prepared"](client, "dg_own", sql, (value,), (parameter_format,),
                                           result_format=result_format, **expect)
            check(execute(), description, [])
            ddl(owner_conn, "CREATE SEQUENCE public.dg_doc_owned OWNED BY public.dg_doc.id")
            row = [oid(client, "dg_doc_owned"), oid(client, "dg_doc"), b"1"]
            check(execute(), description, [row])
            check(execute(namespace, 0), description, [row])
            check(query(client, sql.replace("$1", namespace.decode())), description, [row])
            binary_row = [struct.pack("!I", int(cell)) for cell in row]
            check(execute(result_format=1), binary_description, [binary_row])
            for value in (None, struct.pack("!q", 4294967295)):
                check(execute(value), description, [])
                check(execute(value, result_format=1), binary_description, [])
            ddl(client, "BEGIN", state="T")
            execute(struct.pack("!q", -1), expected=lib["FATAL_ERROR"], code="22003", state="E")
            ddl(client, "ROLLBACK")
            assert query(client, "SELECT 1")[1] == [[b"1"]]
            ddl(owner_conn, f"REVOKE SELECT ON TABLE public.dg_doc FROM {reader}")
            query(client, "SELECT id FROM public.dg_doc", expected=lib["FATAL_ERROR"], code="42501")
            check(execute(), description, [row])
            ddl(owner_conn, "DROP SEQUENCE public.dg_doc_owned")
            check(execute(), description, [])
        ddl(owner_conn, "DROP SEQUENCE public.dg_doc_s")
        ddl(owner_conn, "DROP TABLE public.dg_doc")


if phase == "setup":
    setup()
else:
    assert phase == "workflow"
    workflow()
