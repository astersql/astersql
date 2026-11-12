# Copyright 2026 AsterSQL.
"""Database/shared-comment semantics on an isolated, version-checked PG18 reference."""
import argparse
import json
import os
from pathlib import Path
import runpy
import signal

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pg-bin', type=Path, required=True)
    args = parser.parse_args()
    here = Path(__file__).resolve().parent
    contract = runpy.run_path(str(here / 'xid_contract.py'))
    libdir = contract['command'](args.pg_bin / 'pg_config', '--libdir')
    os.environ.setdefault('PG_LIBPQ_LIBRARY', str(Path(libdir) / ('libpq.dylib' if os.uname().sysname == 'Darwin' else 'libpq.so')))
    lib = runpy.run_path(str(here.parent / 'cat14_50/libpq.py'))
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lib['interrupted'])
    requests = json.loads((here.parent / 'cat14_58/requests.json').read_text())['requests']
    request = next((r for r in requests if r['number'] == 8))
    sql = request['sql']
    description = [(name, oid, size, mod, table, attr, fmt) for name, table, attr, oid, size, mod, fmt in request['response']['fields']]
    query, ddl = (lib['query'], lib['ddl'])
    with contract['reference_cluster'](args.pg_bin, lib['record']) as (endpoint, version):
        with lib['connection'](*endpoint, 'postgres', 'root') as admin:
            ddl(admin, 'CREATE ROLE facts_reader LOGIN')
            ddl(admin, 'CREATE DATABASE facts_reference')
            ddl(admin, 'GRANT CONNECT ON DATABASE facts_reference TO facts_reader')
            with lib['connection'](*endpoint, 'facts_reference', 'root') as owner, lib['connection'](*endpoint, 'facts_reference', 'facts_reader') as reader:
                snapshot = query(reader, sql)
                lib['check_description'](snapshot, description)
                assert snapshot[1][0][1] == b'facts_reference'
                assert snapshot[1][0][2] is None
                before = query(reader, "SELECT oid,xmin FROM pg_namespace WHERE nspname='public'")[1]
                with lib['statement'](reader, 'facts_database', sql, description):
                    ddl(admin, "COMMENT ON DATABASE facts_reference IS '数据库 é'")
                    rows = lib['run_prepared'](reader, 'facts_database', sql)[1]
                    assert rows[0][2] == '数据库 é'.encode()
                    binary = lib['run_prepared'](reader, 'facts_database', sql, result_format=1)
                    assert binary[1][0][2] == '数据库 é'.encode()
                    ddl(admin, 'CREATE DATABASE facts_extra')
                    assert len(lib['run_prepared'](reader, 'facts_database', sql)[1]) == len(rows) + 1
                    ddl(admin, 'DROP DATABASE facts_extra')
                    assert lib['run_prepared'](reader, 'facts_database', sql)[1] == rows
                    ddl(owner, "COMMENT ON SCHEMA public IS 'schema é'")
                    assert query(reader, "SELECT oid,xmin FROM pg_namespace WHERE nspname='public'")[1] == before
                    assert query(reader, "SELECT description FROM pg_description WHERE classoid=2615 AND objoid='public'::regnamespace")[1] == [[b'schema \xc3\xa9']]
                    query(reader, "COMMENT ON DATABASE facts_reference IS 'denied'", expected=lib['FATAL_ERROR'], code='42501')
                    query(reader, "COMMENT ON SCHEMA public IS 'denied'", expected=lib['FATAL_ERROR'], code='42501')
                    ddl(admin, 'REVOKE CONNECT ON DATABASE facts_reference FROM PUBLIC')
                    ddl(admin, 'REVOKE CONNECT ON DATABASE facts_reference FROM facts_reader')
                    assert query(reader, "SELECT has_database_privilege('facts_reference','CONNECT')")[1] == [[b'f']]
                    assert lib['run_prepared'](reader, 'facts_database', sql)[1] == rows
                    ddl(admin, 'COMMENT ON DATABASE facts_reference IS NULL')
                    ddl(owner, 'COMMENT ON SCHEMA public IS NULL')
                    assert lib['run_prepared'](reader, 'facts_database', sql)[1] == snapshot[1]
                    assert query(reader, "SELECT oid,xmin FROM pg_namespace WHERE nspname='public'")[1] == before
                    assert query(reader, "SELECT lanacl FROM pg_language WHERE lanname='internal'")[1] == [[None]]
                lib['record'](batch6_reference=version, scenarios=1, database_comment=True, schema_xmin_unchanged=True)
if __name__ == '__main__':
    main()
