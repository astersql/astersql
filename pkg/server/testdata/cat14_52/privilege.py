# Copyright 2026 AsterSQL.
"""Run the CLI-EMPTY/PRIVILEGE workflow against AsterSQL or a reference cluster."""
import ctypes as c
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import select
import signal
import subprocess
import sys
import tempfile

directory = Path(__file__).resolve().parent
lib = runpy.run_path(str(directory.parent / 'cat14_50' / 'libpq.py'))
connection, query, ddl, check, record = (
    lib[name] for name in ('connection', 'query', 'ddl', 'check', 'record')
)
p, s, i, u, api = (lib[name] for name in ('p', 's', 'i', 'u', 'api'))
execute_params = api('PQexecParams', p, p, s, i, c.POINTER(u),
                     c.POINTER(s), c.POINTER(i), c.POINTER(i), i)
host, port, bootstrap, phase = sys.argv[1:]
database, owner, reader, none = (
    'cat14_52_catalog', 'cat14_52_owner', 'cat14_52_reader', 'cat14_52_none'
)
roles = (owner, reader, none)
psql = Path(os.environ['CAT14_52_PSQL']).resolve()
clean_env = {key: value for key, value in os.environ.items() if not key.startswith('PG')}
clean_env.update(LC_ALL='C', PGHOST=host, PGPORT=port, PGDATABASE=database,
                 PGSSLMODE='disable', PGGSSENCMODE='disable', PGCONNECT_TIMEOUT='5')
flags = [str(psql), '-X', '-E', '-w', '-v', 'ON_ERROR_STOP=1']
extract = re.compile(r'/\*{8} QUERY \*{9}/\n(.*?)/\*{24}/\n', re.S)
set_path = 'SET search_path=public,pg_catalog;'
read = 'SELECT id,label FROM public.cli_probe ORDER BY id;'
lsql = lib['L'].replace('cli_catalog', database)
system = "SELECT oid,nspname FROM pg_catalog.pg_namespace WHERE nspname='pg_catalog';"
reference = int(phase) if phase.isdigit() else None
captures = {}
relation_oid = None
db_oid = None


def client(role, *args, input_sql=None):
    result = subprocess.run([*flags, *args], env={**clean_env, 'PGUSER': role},
                            capture_output=True, text=True, timeout=15, input=input_sql)
    record(role=role, psql_args=args, input_sql=input_sql, exit=result.returncode,
           stdout=result.stdout, stderr=result.stderr)
    return result


def denied_startup():
    # PQconnectStart has no PGresult. Trace only until the expected startup
    # ErrorResponse to extract its SQLSTATE from the real libpq exchange.
    start = api('PQconnectStartParams', p, c.POINTER(s), c.POINTER(s), i)
    poll = api('PQconnectPoll', i, p)
    socket = api('PQsocket', i, p)
    options = {'host': host, 'port': port, 'dbname': database, 'user': none,
               'sslmode': 'disable', 'gssencmode': 'disable', 'connect_timeout': '5'}
    keys = (s * (len(options) + 1))(*(key.encode() for key in options))
    values = (s * (len(options) + 1))(*(value.encode() for value in options.values()))
    libc = c.CDLL(None)
    libc.fdopen.argtypes, libc.fdopen.restype = (i, s), p
    libc.fclose.argtypes, libc.fclose.restype = (p,), i
    with tempfile.TemporaryFile() as trace:
        duplicate = os.dup(trace.fileno())
        stream = libc.fdopen(duplicate, b'w')
        if not stream:
            os.close(duplicate)
            raise RuntimeError('fdopen for startup trace failed')
        conn = start(keys, values, 0)
        try:
            assert conn
            lib['trace'](conn, stream)
            for _ in range(20):
                state = poll(conn)
                if state in (0, 3):  # PGRES_POLLING_FAILED / OK
                    break
                fd = socket(conn)
                assert state in (1, 2) and fd >= 0, state
                readable, writable, _ = select.select(
                    [fd] if state == 1 else [], [fd] if state == 2 else [], [], 5
                )
                assert readable or writable, 'startup poll timed out'
            else:
                raise AssertionError('startup did not finish')
        finally:
            if conn:
                lib['finish'](conn)
            assert libc.fclose(stream) == 0
        trace.seek(0)
        # Discard connection metadata and authentication messages.
        errors = [line for line in trace.read().decode().splitlines()
                  if '\tErrorResponse\t' in line]
    codes = [re.search(r'\bC "([0-9A-Z]{5})"', line) for line in errors]
    sqlstates = [match[1] for match in codes if match]
    record(role=none, startup_poll=state, sqlstates=sqlstates)
    assert state == 0 and sqlstates == ['42501'], sqlstates
    out = client(none, '-Atc', 'SELECT 1;')
    assert out.returncode == 2 and not out.stdout
    assert 'permission denied for database' in out.stderr


def setup(bootstrap_conn):
    for role in roles:
        ddl(bootstrap_conn, f'CREATE ROLE {role} LOGIN;')
    ddl(bootstrap_conn, f'CREATE DATABASE {database};')
    ddl(bootstrap_conn, f'ALTER DATABASE {database} OWNER TO {owner};')


def psql_catalog(label, role, conn, command, expected_exit):
    out = client(role, '-c', set_path, '-c', command)
    queries = extract.findall(out.stdout)
    assert queries, (label, out.returncode, out.stderr)
    assert out.returncode == expected_exit, (label, out.returncode, out.stderr)
    replay = []

    def cell(value, field):
        if value is None:
            return None
        # Normalize only the relation identity proven by the local catalog.
        if field[0] == 'oid' and relation_oid is not None and value == relation_oid:
            return '<relation-oid>'
        return value.decode()

    for sql in queries:
        fields, rows, params = query(conn, sql)
        assert not params and all(field[-1] == 0 for field in fields)
        replay.append(dict(fields=[list(field) for field in fields], rows=[
            [cell(value, field) for value, field in zip(row, fields)] for row in rows
        ]))
    stdout = out.stdout
    if relation_oid is not None:
        stdout = stdout.replace(f"'{relation_oid.decode()}'", "'<relation-oid>'")

    captures[label] = dict(exit=out.returncode, stdout=stdout,
                           stderr=out.stderr, replay=replay)


def extended(conn, sql, result_format=0, expected=lib['TUPLES_OK'], **kwargs):
    result = execute_params(conn, sql.encode(), 0, None, None, None, None, result_format)
    return lib['observe'](conn, result, 'PQexecParams', sql, param_values=[],
                          param_lengths=[], param_formats=[], result_format=result_format,
                          expected=expected, **kwargs)


def catalog(conn, present):
    global relation_oid, db_oid
    result = query(conn, lsql)
    assert len(result[1]) == 1
    oid = result[1][0][0]
    assert int(oid) > 0 and (db_oid is None or oid == db_oid)
    db_oid = oid
    check(result, lib['L_FIELDS'], [[oid, database.encode()]])
    check(query(conn, system),
          lib['metadata'](('oid', 26, 4, 2615, 1), ('nspname', 19, 64, 2615, 2)),
          [[b'11', b'pg_catalog']])
    rel = query(conn, lib['R'])
    attributes = query(conn, lib['C'])
    if present:
        assert len(rel[1]) == 1
        oid = rel[1][0][0]
        assert int(oid) > 0 and (relation_oid is None or oid == relation_oid)
        relation_oid = oid
        check(rel, lib['R_FIELDS'], [[oid, b'public', b'cli_probe', b'r']])
        check(attributes, lib['C_FIELDS'], [
            [oid, b'1', b'id', b'23', b'-1', b't'],
            [oid, b'2', b'label', b'1043', b'11', b'f'],
        ])
    else:
        check(rel, lib['R_FIELDS'], [])
        check(attributes, lib['C_FIELDS'], [])


def probe(label, role, present, visible, readable, schema_usage=True, list_db=False):
    with connection(host, port, database, role) as conn:
        ddl(conn, set_path)
        assert query(conn, 'SELECT current_user;')[1] == [[role.encode()]]
        catalog(conn, present)
        if list_db:
            psql_catalog(label + '/database', role, conn, r'\l ' + database, 0)
        psql_catalog(label + '/unqualified', role, conn, r'\dt', 0)
        psql_catalog(label + '/description', role, conn, r'\d public.cli_probe',
                     0 if present else 1)
        if not present:
            return
        visible_sql = f'SELECT pg_catalog.pg_table_is_visible({int(relation_oid)}::oid);'
        assert query(conn, visible_sql)[1] == [[b't' if visible else b'f']]
        statement = read if readable else 'SELECT * FROM public.cli_probe;'
        if readable:
            fields, rows, _ = query(conn, statement)
            assert [field[:4] for field in fields] == [
                ('id', 23, 4, -1), ('label', 1043, -1, 11)
            ]
            assert rows == [[b'52', None], [b'53', b'']]
        else:
            query(conn, statement, lib['FATAL_ERROR'], code='42501')
            assert query(conn, 'SELECT 1;')[1] == [[b'1']]

        # An ON_ERROR_STOP script aborts on the denied read. A fresh psql
        # connection can still query the same catalog and recover.
        result = client(role, '-At', '-v', 'VERBOSITY=verbose', '-f', '-',
                        input_sql=statement + '\n')
        assert result.returncode == (0 if readable else 3)
        if readable:
            assert result.stdout == '52|\n53|\n'
        else:
            assert '42501:' in result.stderr, result.stderr
            assert ('permission denied for table' if schema_usage
                    else 'permission denied for schema') in result.stderr, result.stderr
            recovered = client(role, '-Atc', 'SELECT 1;')
            assert (recovered.returncode, recovered.stdout) == (0, '1\n')


def workflow(admin, owner_conn):
    if reference:
        assert lib['server_version'](admin) == reference
    record(server_version=lib['server_version'](admin))
    query(admin, 'SELECT version();')
    ddl(admin, 'ALTER SCHEMA public OWNER TO root;')
    ddl(admin, f'REVOKE CONNECT ON DATABASE {database} FROM PUBLIC;')
    ddl(admin, f'GRANT CONNECT ON DATABASE {database} TO {reader};')
    ddl(admin, 'REVOKE USAGE ON SCHEMA public FROM PUBLIC;')
    ddl(admin, f'GRANT USAGE,CREATE ON SCHEMA public TO {owner};')
    ddl(admin, f'GRANT USAGE ON SCHEMA public TO {reader};')

    denied_startup()
    probe('empty/owner', owner, False, False, False, list_db=True)
    probe('empty/reader', reader, False, False, False, list_db=True)
    ddl(owner_conn, lib['CREATE'])
    ddl(owner_conn, "INSERT INTO public.cli_probe VALUES (52, NULL), (53, '');")
    probe('live/owner', owner, True, True, True)
    probe('no-select/reader', reader, True, True, False)

    ddl(owner_conn, f'GRANT SELECT ON public.cli_probe TO {reader};')
    probe('granted/reader', reader, True, True, True)
    ddl(admin, f'REVOKE USAGE ON SCHEMA public FROM {reader};')
    probe('no-usage/reader', reader, True, False, False, schema_usage=False)
    ddl(admin, f'GRANT USAGE ON SCHEMA public TO {reader};')
    probe('usage-restored/reader', reader, True, True, True)
    ddl(owner_conn, f'REVOKE SELECT ON public.cli_probe FROM {reader};')
    probe('revoked/reader', reader, True, True, False)

    ddl(admin, f'GRANT CONNECT ON DATABASE {database} TO {none};')
    probe('connect-granted/none', none, True, False, False, schema_usage=False)
    ddl(admin, f'REVOKE CONNECT ON DATABASE {database} FROM {none};')
    denied_startup()

    missing = lib['MISSING']
    with connection(host, port, database, reader) as conn:
        check(extended(conn, system, result_format=1),
              [('oid', 26, 4, -1, 2615, 1, 1), ('nspname', 19, 64, -1, 2615, 2, 1)],
              [[(11).to_bytes(4, 'big'), b'pg_catalog']])
        match_sql = """SELECT nspname !~ '^pg_' AS matches_prefix,
                            nspname !~ '^public$' AS differs,
                            NULL !~ '^pg_' AS unknown
                     FROM pg_catalog.pg_namespace WHERE nspname='pg_catalog';"""
        check(query(conn, match_sql),
              lib['metadata'](*((name, 16, 1, 0, 0) for name in
                               ('matches_prefix', 'differs', 'unknown'))),
              [[b'f', b't', None]])
        query(conn, missing, lib['FATAL_ERROR'], code='42P01')
        assert query(conn, 'SELECT 1;')[1] == [[b'1']]
        ddl(conn, 'BEGIN;', 'T')
        try:
            with lib['trace_sync'](conn):
                extended(conn, missing, expected=lib['FATAL_ERROR'], state='E', code='42P01')
        finally:
            ddl(conn, 'ROLLBACK;')
        assert query(conn, 'SELECT 1;')[1] == [[b'1']]
    ddl(owner_conn, lib['DROP'])
    probe('dropped/reader', reader, False, False, False)


signal.signal(signal.SIGINT, lib['interrupted'])
signal.signal(signal.SIGTERM, lib['interrupted'])
version = subprocess.check_output([psql, '--version'], env=clean_env, text=True).strip()
assert version == 'psql (PostgreSQL) 18.6' and lib['lib_version']() == 180006
record(psql_version=version, psql_sha256=hashlib.sha256(psql.read_bytes()).hexdigest(),
       libpq_version=lib['lib_version'](), library=os.path.realpath(lib['library']))

with connection(host, port, bootstrap, 'root') as bootstrap_conn:
    if phase == 'setup':
        setup(bootstrap_conn)
    else:
        try:
            if reference:
                setup(bootstrap_conn)
            with (connection(host, port, database, 'root') as admin,
                  connection(host, port, database, owner) as owner_conn):
                workflow(admin, owner_conn)
        finally:
            ddl(bootstrap_conn, f'DROP DATABASE IF EXISTS {database};')
            if reference:
                for role in reversed(roles):
                    ddl(bootstrap_conn, f'DROP ROLE IF EXISTS {role};')
        if reference:
            Path(os.environ['CAT14_52_CAPTURE']).write_text(
                json.dumps(captures, ensure_ascii=False, indent=2) + '\n'
            )
        else:
            groups = json.loads((directory / 'psql18_6.json').read_text())
            expected = {label: group['capture'] for group in groups for label in group['labels']}
            assert set(captures) == set(expected)
            for label, capture in captures.items():
                for part, value in capture.items():
                    assert value == expected[label][part], (label, part)
record(phase=phase, psql_catalog_commands=len(captures),
       catalog_replays=sum(len(entry['replay']) for entry in captures.values()), passed=True)
