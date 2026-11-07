# Copyright 2026 AsterSQL.
"""Run fixed psql and replay its captured requests with libpq column metadata."""
from pathlib import Path
import ctypes as c
import hashlib
import json
import os
import re
import runpy
import signal
import subprocess
import sys
import tempfile

directory = Path(__file__).resolve().parent
lib = runpy.run_path(str(directory.parent / 'cat14_50' / 'libpq.py'))
host, port, bootstrap, admin, reference = sys.argv[1:]
reference = int(reference)
capture = json.loads((directory / 'psql18_6.json').read_text())
record, connection = lib['record'], lib['connection']
database, owner = 'cli_catalog', 'cat14_51_owner'
client = os.environ['CAT14_51_PSQL']
env = {k: v for k, v in os.environ.items() if not k.startswith('PG')}
env.update(LC_ALL='C', PGHOST=host, PGPORT=port, PGUSER=owner,
           PGDATABASE=database, PGSSLMODE='disable', PGGSSENCMODE='disable',
           PGCONNECT_TIMEOUT='5')
psql = [client, '-X', '-E', '-w', '-v', 'ON_ERROR_STOP=1']
version = subprocess.check_output([client, '--version'], env=env, text=True).strip()
assert version == 'psql (PostgreSQL) 18.6', version
record(psql_version=version, psql_sha256=hashlib.sha256(Path(client).read_bytes()).hexdigest(),
       libpq_version=lib['lib_version'](), library=os.path.realpath(lib['library']))
assert lib['lib_version']() == 180006
signal.signal(signal.SIGTERM, lib['interrupted'])
signal.signal(signal.SIGINT, lib['interrupted'])
extract = re.compile(r'/\*{8} QUERY \*{9}/\n(.*?)/\*{24}/\n', re.S)
identity = """SELECT c.oid FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
WHERE n.nspname='public' AND c.relname='cli_probe';"""
failures = []
snapshots = {}
active = {}


def sql(conn, statement, phase):
    result = lib['execute'](conn, statement.encode())
    assert result, statement
    try:
        fields = []
        for col in range(lib['fields'](result)):
            name, *attrs = [fn(result, col) for fn in lib['field_api']]
            fields.append([name.decode(), *attrs])
        rows = [
            [None if lib['is_null'](result, row, col) else c.string_at(
                lib['value'](result, row, col), lib['length'](result, row, col)).decode()
             for col in range(len(fields))]
            for row in range(lib['tuples'](result))
        ]
        status = lib['status'](result)
        diagnostics = {key: val.decode() for key in 'SVCMDHP'
                       if (val := lib['error_field'](result, ord(key))) is not None}
        ready = {0: 'I', 2: 'T', 3: 'E'}[lib['transaction'](conn)]
        record(phase=phase, sql=statement, params=[], result_format=0, status=status,
               ready=ready, diagnostics=diagnostics, fields=fields, rows=rows,
               tag=lib['command'](result).decode())
        return (status, fields, rows, diagnostics.get('C'), ready)
    finally:
        lib['clear'](result)


def require(condition, message):
    if not condition:
        failures.append(message)


def ddl(conn, statement):
    assert sql(conn, statement, 'fixture')[0] == 1, statement


def probe(conn, label, command):
    expected = capture[label]
    expected_stdout = expected['stdout']
    expected_stderr = expected['stderr']
    expected_exit = expected['exit']
    out = subprocess.run([*psql, '-c', 'SET search_path=public,pg_catalog;', '-c', command],
                         env=env, text=True, capture_output=True, timeout=15)
    record(label=label, psql_command=command, exit=out.returncode,
           stdout=out.stdout, stderr=out.stderr)
    require(out.returncode == expected_exit, f'{label} psql exit {out.returncode} != {expected_exit}')
    actual = extract.findall(out.stdout)
    original = extract.findall(expected_stdout)
    assert original, label
    # \\d issues follow-ups using the relation OID returned by its first query.
    # Map only that literal for independent replay. Each native -E query is logged above.
    refs = re.search(r"WHERE c\.oid = '([0-9]+)'", expected_stdout)
    if refs:
        assert active['oid'], label
        original = [re.sub(r"(?<=')" + refs[1] + r"(?=')", active['oid'], q) for q in original]
    require(actual == original, f'{label} generated SQL differs or is incomplete')
    require(out.stdout.removeprefix('SET\n') == expected_stdout if not refs
            else extract.sub('', out.stdout.removeprefix('SET\n')) == extract.sub('', expected_stdout),
            f'{label} psql stdout differs')
    require(out.stderr == expected_stderr, f'{label} psql stderr differs')
    assert len(original) == len(expected['replay']), label
    for index, (query, expected_result) in enumerate(zip(original, expected['replay']), 1):
        status, fields, rows, code, ready = sql(conn, query, f'{label}/replay/{index}')
        require(status == 2 and ready == 'I',
                f'{label}/replay/{index} status {status} SQLSTATE {code} ready {ready}')
        if status != 2:
            require(sql(conn, 'SELECT 1;', 'recovery')[2] == [['1']], f'{label}/{index} recovery')
            continue
        expected_rows = expected_result['rows']
        if label.endswith('_d') and refs and index == 1:
            expected_rows = [[active['oid'], *row[1:]] for row in expected_rows]
        require(rows == expected_rows, f'{label}/replay/{index} rows {rows!r} != {expected_rows!r}')
        require(fields == expected_result['fields'],
                f"{label}/replay/{index} fields {fields!r} != {expected_result['fields']!r}")


def get_oid(conn, label, present):
    rows = sql(conn, identity, 'manual_identity/' + label)[2]
    assert len(rows) == int(present), (label, rows)
    active['oid'] = rows[0][0] if present else None
    snapshots[label] = active['oid']


def workflow(conn):
    record(server_version=lib['server_version'](conn),
           server_version_string=lib['param_status'](conn, b'server_version').decode())
    if reference:
        assert lib['server_version'](conn) == reference
    sql(conn, 'SELECT version();', 'server_build')
    ddl(conn, 'SET search_path=public,pg_catalog;')
    get_oid(conn, 'before', False)
    probe(conn, 'list', r'\l cli_catalog')
    # The detail requests also contain these expressions on paths that return
    # no policy or publication rows. Exercise them with nonempty inputs.
    aggregate = '''
SELECT (SELECT pg_catalog.string_agg(s::pg_catalog.text, ',')
        FROM pg_catalog.generate_series(1, 3) s),
       pg_catalog.array_to_string(
         ARRAY(SELECT r.rolname FROM pg_catalog.pg_roles r
               WHERE r.oid = d.datdba ORDER BY 1), ',')
FROM pg_catalog.pg_database d
WHERE d.datname = 'cli_catalog';'''
    status, _, rows, _, ready = sql(conn, aggregate, 'manual_nonempty_detail_expressions')
    require((status, rows, ready) == (2, [['1,2,3', owner]], 'I'),
            'detail expressions with nonempty inputs')
    invalid_regex = '''
SELECT c.relname FROM pg_catalog.pg_class c
WHERE c.relname OPERATOR(pg_catalog.~) '(' COLLATE pg_catalog.default;'''
    status, _, _, code, ready = sql(conn, invalid_regex, 'manual_invalid_pattern')
    require((status, code, ready) == (7, '2201B', 'I'), 'invalid regex SQLSTATE')

    probe(conn, 'before_dt', r'\dt public.cli_probe')
    probe(conn, 'before_d', r'\d public.cli_probe')
    ddl(conn, 'CREATE TABLE public.cli_probe (id integer NOT NULL, label varchar(7));')
    get_oid(conn, 'created', True)
    probe(conn, 'created_dt', r'\dt public.cli_probe')
    probe(conn, 'created_d', r'\d public.cli_probe')

    probe(conn, 'functions', r'\df pg_catalog.pg_get_function_*')
    alter = sql(conn, 'ALTER TABLE public.cli_probe ALTER COLUMN label TYPE varchar(11);', 'fixture')
    require(alter[0] == 1, f'ALTER TYPE returned {alter[3]}')
    get_oid(conn, 'altered', True)
    probe(conn, 'altered_d', r'\d public.cli_probe')
    ddl(conn, 'DROP TABLE public.cli_probe;')
    get_oid(conn, 'dropped', False)
    probe(conn, 'dropped_dt', r'\dt public.cli_probe')
    probe(conn, 'dropped_d', r'\d public.cli_probe')
    ddl(conn, 'CREATE TABLE public.cli_probe (id integer NOT NULL, note varchar(5));')
    get_oid(conn, 'recreated', True)
    probe(conn, 'recreated_dt', r'\dt public.cli_probe')
    probe(conn, 'recreated_d', r'\d public.cli_probe')
    require(snapshots['created'] == snapshots['altered'] != snapshots['recreated'], str(snapshots))
    missing = 'SELECT oid FROM pg_catalog.pg_missing;'
    for state, error_state in [('I', 'I'), ('T', 'E')]:
        if state == 'T':
            ddl(conn, 'BEGIN;')
        status, _, _, code, ready = sql(conn, missing, 'manual_recovery')
        require((status, code, ready) == (7, '42P01', error_state), str((status, code, ready)))
        if state == 'T':
            ddl(conn, 'ROLLBACK;')
        require(sql(conn, 'SELECT 1;', 'manual_recovery')[2] == [['1']], 'manual recovery')
    psql_error = subprocess.run([*psql, '-c', missing], env=env, text=True,
                                capture_output=True, timeout=15)
    record(psql_command=missing, manual=True, exit=psql_error.returncode,
           stdout=psql_error.stdout, stderr=psql_error.stderr)
    require(psql_error.returncode == 1, 'manual psql error exit')
    recovery = subprocess.run([*psql, '-Atc', 'SELECT 1;'], env=env, text=True,
                              capture_output=True, timeout=15)
    record(psql_command='SELECT 1;', manual=True, exit=recovery.returncode,
           stdout=recovery.stdout, stderr=recovery.stderr)
    require((recovery.returncode, recovery.stdout) == (0, '1\n'), 'new psql connection recovery')
    ddl(conn, 'DROP TABLE public.cli_probe;')
    script = r'''\l cli_catalog
\dt public.cli_probe
CREATE TABLE public.cli_probe (id integer NOT NULL, label varchar(7));
\dt public.cli_probe
\d public.cli_probe
DROP TABLE public.cli_probe;
\dt public.cli_probe
\d public.cli_probe
'''
    with tempfile.NamedTemporaryFile(mode='w', suffix='.sql') as probe_file:
        probe_file.write(script)
        probe_file.flush()
        result = subprocess.run([*psql, '-c', 'SET search_path=public,pg_catalog;',
                                 '-f', probe_file.name],
                                env=env, text=True, capture_output=True, timeout=15)
    record(script=script, exit=result.returncode,
           stdout=result.stdout, stderr=result.stderr)
    require(result.returncode == 3 and len(extract.findall(result.stdout)) == 15
            and 'character varying(7)' in result.stdout and 'DROP TABLE' in result.stdout
            and 'Did not find any relation named' in result.stderr,
            'strict -f lifecycle stopped before the expected final no-match')

    ddl(conn, 'BEGIN;')
    with lib['trace_sync'](conn):
        params = lib['api']('PQexecParams', lib['p'], lib['p'], lib['s'], lib['i'],
                            c.POINTER(lib['u']), c.POINTER(lib['s']),
                            c.POINTER(lib['i']), c.POINTER(lib['i']), lib['i'])
        lib['observe'](conn, params(conn, missing.encode(), 0, None, None, None, None, 0),
                       'PQexecParams', missing, expected=7, code='42P01', state='E',
                       param_values=[], param_formats=[], result_format=0)
    ddl(conn, 'ROLLBACK;')
    require(sql(conn, 'SELECT 1;', 'manual_extended_recovery')[2] == [['1']],
            'manual extended recovery')

    record(oid_snapshots=snapshots, failures=failures)
    assert not failures, failures


if not reference and os.environ['CAT14_51_PHASE'] == 'setup':
    with connection(host, port, bootstrap, admin) as conn:
        ddl(conn, f'CREATE ROLE {owner} LOGIN;')
        ddl(conn, f'CREATE DATABASE {database};')
else:
    with connection(host, port, database, admin) as manager:
        ddl(manager, f'ALTER SCHEMA public OWNER TO {admin};')
        if not reference:
            ddl(manager, f'ALTER DATABASE {database} OWNER TO {owner};')
        ddl(manager, f'GRANT USAGE,CREATE ON SCHEMA public TO {owner};')
        with connection(host, port, database, owner) as conn:
            ddl(manager, f'REVOKE CREATE ON SCHEMA public FROM {owner};')
            try:
                status, _, _, code, ready = sql(
                    conn, 'CREATE TABLE public.cli_probe (id integer);', 'permission')
                assert (status, code, ready) == (7, '42501', 'I')
                assert sql(conn, 'SELECT 1;', 'permission_recovery')[2] == [['1']]
            finally:
                ddl(manager, f'GRANT CREATE ON SCHEMA public TO {owner};')
            try:
                workflow(conn)
            finally:
                if lib['transaction'](conn) in (2, 3):
                    ddl(conn, 'ROLLBACK;')
                ddl(conn, 'DROP TABLE IF EXISTS public.cli_probe;')
