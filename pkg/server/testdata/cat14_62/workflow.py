# Copyright 2026 AsterSQL.
"""Run fixed GORM and pgJDBC clients on the same isolated catalog fixture."""
import difflib
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
lib = runpy.run_path(str(HERE.parent / 'cat14_50/libpq.py'))
connection, ddl, query = (lib[key] for key in ('connection', 'ddl', 'query'))
HOST, PORT, BOOT, PHASE = sys.argv[1:]
DB, OWNER, READER = 'cat14_62', 'cat14_62_owner', 'cat14_62_reader'
CLEAN_ENV = {key: value for key, value in os.environ.items() if not key.startswith('PG')}
R = """SELECT c.oid, c.relname, c.relkind FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relname='orm_child';"""
C = """SELECT a.attnum, a.attname, a.atttypid, a.atttypmod, a.attnotnull, a.attidentity,
pg_catalog.format_type(a.atttypid,a.atttypmod) AS type_spec,
pg_catalog.pg_get_expr(d.adbin,a.attrelid) AS default_expr FROM pg_catalog.pg_attribute a
LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum
WHERE a.attrelid='public.orm_child'::regclass::oid AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum;"""
TYPES = [21, 19, 26, 23, 16, 18, 25, 25]


def command(args, **kwargs):
    result = subprocess.run(args, text=True, capture_output=True, timeout=90, **kwargs)
    print('client exit=', result.returncode, flush=True)
    print(result.stdout, flush=True)
    if result.returncode:
        raise RuntimeError(result.stderr)
    return result.stdout


def build(directory):
    for file in ('go.mod', 'go.sum', 'reflect.go'):
        shutil.copyfile(HERE / (file + '.txt'), directory / file)
    env = {**CLEAN_ENV, 'GOTOOLCHAIN': 'go1.25.14', 'GOWORK': 'off'}
    binary = directory / 'reflect'
    command(['go', 'build', '-mod=readonly', '-trimpath', '-o', str(binary), '.'], cwd=directory, env=env)
    version = command(['go', 'version', '-m', str(binary)], env=env)
    for dependency in ('go1.25.14', 'gorm.io/gorm\tv1.25.12', 'gorm.io/driver/postgres\tv1.5.9',
                       'github.com/jackc/pgx/v5\tv5.5.5'):
        assert dependency in version, dependency
    print('client SHA-256=' + hashlib.sha256(binary.read_bytes()).hexdigest())
    return binary


def gorm(binary, role, *args, origins=None):
    env = {**CLEAN_ENV, 'PGHOST': HOST, 'PGPORT': PORT, 'PGUSER': role,
           'PGDATABASE': DB, 'PGSSLMODE': 'disable'}
    print('GORM role=', role, 'scenario=', args, flush=True)
    trace = command([str(binary), *args], env=env)
    data = {}
    for line in trace.splitlines():
        if line.startswith('RESULT '):
            _, key, value = line.split(' ', 2)
            data[key] = json.loads(value)
    assert data['recovery'] == 1
    ready = re.findall(r'^B\tReadyForQuery\t\d+\t ([ITE])$', trace, re.M)
    assert ready and ready[-1] == 'I'
    if args[0] == 'transaction':
        assert 'T' in ready and 'E' in ready, ready
    assert re.search(r'^B\tRowDescription\t\d+\t 1 "table_name" \d+ 3 19 64 -1 0$', trace, re.M)
    if args == ('columns', 'orm_child') and data['state'] == '':
        assert re.search(r'"column_name" \d+ 4 19 64 -1 0 "\?column\?" 0 0 16 1 -1 1', trace)
        assert '"note" ' in trace and '1043 -1 34 0' in trace, 'missing base column Describe'
    if origins is not None:
        data['wire'] = descriptions(trace, origins)
        requests = re.findall(
            r'^F\t(?:Parse\t\d+\t "[^"]+" "(.*?)" 0|(?:Bind|Query)\t\d+\t (.*?))$',
            trace, re.M | re.S,
        )
        data['requests'] = [sql or bindings for sql, bindings in requests]
        data['parsed'] = [sql for sql, _ in requests if sql]
    return data


def dotted():
    java = os.environ.get('PG_JAVA', 'java')
    driver = Path(os.environ['PG_JDBC_42_7_8']).resolve(strict=True)
    out = command([java, '-cp', str(driver), str(HERE / 'DottedColumns.java'), HOST, PORT], env=CLEAN_ENV)
    return [line for line in out.splitlines() if line.startswith('RESULT ')]


def descriptions(trace, origins):
    frames = []
    for line in trace.splitlines():
        if not line.startswith('B\tRowDescription\t'):
            continue
        payload = line.split('\t', 3)[3].strip()
        fields = re.findall(r'"([^"]+)" (\d+) (-?\d+) (\d+) (-?\d+) (-?\d+) ([01])', payload)
        assert len(fields) == int(payload.split(' ', 1)[0]), line
        normalized = []
        for name, source, attribute, oid, size, modifier, mode in fields:
            # The engine uses the expression spelling for this standalone
            # identity projection. GORM consumes it by position.
            if name == 'CURRENT_DATABASE()':
                assert (source, attribute, oid, size, modifier, mode) == ('0', '0', '19', '64', '-1', '0')
                name = 'current_database'
            normalized.append(':'.join((name, origins.get(source, source), attribute, oid, size, modifier, mode)))
        frames.append(' '.join(normalized))
    return frames


def inspect(conn, name, expected):
    columns = C.replace('public.orm_child', name)
    fields, rows, _ = query(conn, columns)
    assert [f[1] for f in fields] == TYPES, fields
    values = [[v.decode() if v is not None else None for v in row] for row in rows]
    assert [row[:-1] for row in values] == expected, values
    return values


def describe_requests(conn, requests):
    oids = []
    for index, sql in enumerate(requests):
        name = f'cat14_62_{index}'.encode()
        prepare = lib['prepare'](conn, name, sql.encode(), 0, None)
        try:
            assert prepare and lib['status'](prepare) == lib['COMMAND_OK'], sql
        finally:
            lib['clear'](prepare)
        result = lib['describe'](conn, name)
        try:
            assert result and lib['status'](result) == lib['COMMAND_OK'], sql
            oids.append([lib['param_type'](result, n) for n in range(lib['param_count'](result))])
        finally:
            lib['clear'](result)
            closed = lib['close_prepared'](conn, name)
            assert closed and lib['status'](closed) == lib['COMMAND_OK'], sql
            lib['clear'](closed)
    assert oids == [[25], [], [19, 19], [19, 19, 25], [19, 19], [19], []], oids
    print('parameter OIDs from original requests=', oids)
    return oids


def setup():
    with connection(HOST, PORT, BOOT, 'root') as conn:
        for sql in [f'CREATE ROLE {OWNER} LOGIN', f'CREATE ROLE {READER} LOGIN',
                    f'CREATE DATABASE {DB}', f'ALTER DATABASE {DB} OWNER TO {OWNER}']:
            ddl(conn, sql)


def workflow(binary):
    with connection(HOST, PORT, DB, 'root') as admin:
        query(admin, 'SELECT version()')
        for sql in ['ALTER SCHEMA public OWNER TO root', f'GRANT CONNECT ON DATABASE {DB} TO {READER}',
                    f'GRANT USAGE,CREATE ON SCHEMA public TO {OWNER}', f'GRANT USAGE ON SCHEMA public TO {READER}']:
            ddl(admin, sql)
    with connection(HOST, PORT, DB, OWNER) as owner, connection(HOST, PORT, DB, READER) as reader:
        fields, database, _ = query(owner, 'SELECT current_catalog')
        assert fields == [('current_catalog', 19, 64, -1, 0, 0, 0)] and database == [[DB.encode()]]
        empty = gorm(binary, OWNER, 'tables')
        assert empty['tables'] == []
        arithmetic = ' FROM pg_catalog.pg_type WHERE oid = 21'
        fields, products, _ = query(owner, 'SELECT 8 * typlen, typlen * NULL' + arithmetic)
        assert [field[1] for field in fields] == [23, 21] and products == [[b'16', None]]
        query(owner, 'SELECT 32767::smallint * typlen' + arithmetic, lib['FATAL_ERROR'], code='22003')
        query(owner, "SELECT 1 LIMIT '-1'", lib['FATAL_ERROR'], code='2201W')
        r_fields, r_empty, _ = query(owner, R)
        assert not r_empty
        query(owner, C, lib['FATAL_ERROR'], code='42P01')
        missing = gorm(binary, OWNER, 'columns', 'orm_child')
        assert missing['state'] == '42P01', missing
        for sql in [
            'CREATE TABLE public.orm_parent (a integer, b integer, PRIMARY KEY (b,a))',
            """CREATE TABLE public.orm_child (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
            a integer NOT NULL, b integer, note varchar(30) DEFAULT 'draft',
            CONSTRAINT orm_fk FOREIGN KEY (b,a) REFERENCES public.orm_parent(b,a))""",
            'CREATE TABLE public."Orm.Mixed" ("Key.ID" integer PRIMARY KEY)',
            'CREATE TABLE public.orm_refresh (id integer PRIMARY KEY, note varchar(7))',
            "COMMENT ON COLUMN public.orm_child.note IS 'column reflection'",
        ]:
            ddl(owner, sql)
        expected = [['1', 'id', '20', '-1', 't', 'a', 'bigint'],
                    ['2', 'a', '23', '-1', 't', '', 'integer'],
                    ['3', 'b', '23', '-1', 'f', '', 'integer'],
                    ['4', 'note', '1043', '34', 'f', '', 'character varying(30)']]
        columns = inspect(owner, 'public.orm_child', expected)
        assert [row[-1] for row in columns[:3]] == [None] * 3 and "'draft'" in columns[3][-1]
        inspect(owner, 'public."Orm.Mixed"', [['1', 'Key.ID', '23', '-1', 't', '', 'integer']])
        fields, tables, _ = query(reader, R)
        assert fields == r_fields and [row[1:] for row in tables] == [[b'orm_child', b'r']], tables
        assert query(reader, """SELECT 'public.orm_child'::regclass::oid""")[1] == [[tables[0][0]]]
        hidden = """SELECT column_name FROM information_schema.columns
WHERE table_schema='public' AND table_name='orm_child' ORDER BY ordinal_position"""
        assert not query(reader, hidden)[1]
        standard = """SELECT c.oid,c.relname FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='information_schema'
AND c.relname IN ('tables','columns','table_constraints')"""
        ids = query(owner, standard)[1]
        origins = {oid.decode(): 'information_schema.' + name.decode() for oid, name in ids}
        origins[tables[0][0].decode()] = 'public.orm_child'
        assert len(origins) == 4, origins
        own = gorm(binary, OWNER, 'columns', 'orm_child', origins=origins)
        assert own['state'] == '' and own['tables'] == ['Orm.Mixed', 'orm_child', 'orm_parent', 'orm_refresh'], own
        own['parameter_oids'] = describe_requests(owner, own.pop('parsed'))
        ddl(owner, f'GRANT SELECT ON public.orm_child TO {READER}')
        assert query(reader, hidden)[1] == [[b'id'], [b'a'], [b'b'], [b'note']]
        granted = gorm(binary, READER, 'columns', 'orm_child', origins=origins)
        assert granted['state'] == '' and granted['tables'] == ['orm_child'], granted
        assert own['wire'] == granted.pop('wire')
        assert own['requests'] == granted.pop('requests')
        assert describe_requests(reader, granted.pop('parsed')) == own['parameter_oids']
        ddl(owner, f'REVOKE SELECT ON public.orm_child FROM {READER}')
        assert not query(reader, hidden)[1] and query(reader, R)[1] == tables
        revoked = gorm(binary, READER, 'columns', 'orm_child')
        assert revoked['state'] == '42501' and revoked['tables'] == [], revoked
        refresh = gorm(binary, OWNER, 'refresh')
        assert [c['Name'] for c in refresh['before']] == ['id', 'note'], refresh
        assert [c['Name'] for c in refresh['after']] == ['id', 'label'], refresh
        mixed_oid_sql = """SELECT 'public."Orm.Mixed"'::regclass::oid"""
        original_mixed = query(owner, mixed_oid_sql)[1]
        jdbc = dotted()
        assert query(owner, mixed_oid_sql)[1] != original_mixed
        inspect(owner, 'public."Orm.Mixed"', [
            ['1', 'Key.ID', '23', '-1', 't', '', 'integer'],
            ['2', 'New.Note', '1043', '11', 'f', '', 'character varying(7)'],
        ])
        recovery = gorm(binary, OWNER, 'transaction')
        assert recovery['state'] == '42P01' and recovery['aborted'] == '25P02', recovery
        for table in ('orm_child', 'orm_parent', '"Orm.Mixed"', 'orm_refresh'):
            ddl(owner, f'DROP TABLE public.{table}')
        assert not query(owner, R)[1]
    snapshot = json.dumps({'owner': own, 'reader': granted, 'revoked': revoked,
                           'refresh': refresh, 'jdbc': jdbc}, sort_keys=True, indent=2) + '\n'
    if PHASE == 'capture':
        print('SNAPSHOT ' + json.dumps(snapshot))
    else:
        expected = (HERE / 'postgresql18.snapshot').read_text()
        assert snapshot == expected, ''.join(difflib.unified_diff(expected.splitlines(True), snapshot.splitlines(True)))


if PHASE == 'setup':
    setup()
else:
    with tempfile.TemporaryDirectory(prefix='cat14-62-gorm-') as temp:
        workflow(build(Path(temp)))
