# Copyright 2026 AsterSQL.
"""Check actual fixed GORM and JDBC requests against PostgreSQL 18."""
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
connection, ddl, query, metadata = (lib[k] for k in ('connection', 'ddl', 'query', 'metadata'))
HOST, PORT, BOOT, PHASE = sys.argv[1:]
DB, OWNER, READER = 'cat14_64', 'cat14_64_owner', 'cat14_64_reader'
ENV = {k: v for k, v in os.environ.items() if not k.startswith('PG')}
MISSING = "SELECT oid FROM pg_catalog.pg_missing"
RELATION = """SELECT c.oid,c.relname,c.relkind FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relname='orm_child'"""
ATTRIBUTES = """SELECT a.attnum,a.attname,a.atttypid,a.atttypmod,a.attnotnull,a.attidentity,
pg_catalog.format_type(a.atttypid,a.atttypmod) AS type_spec,pg_catalog.pg_get_expr(d.adbin,a.attrelid) AS default_expr
FROM pg_catalog.pg_attribute a LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum
WHERE a.attrelid='{relation}'::regclass::oid AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"""
STANDARD = """SELECT column_name,column_default,is_identity,identity_generation,identity_increment,is_generated,generation_expression
FROM information_schema.columns WHERE table_schema='public' AND table_name='{table}' ORDER BY ordinal_position"""
ATTR_FIELDS = metadata(('attnum',21,2,1249,5), ('attname',19,64,1249,2),
    ('atttypid',26,4,1249,3), ('atttypmod',23,4,1249,6), ('attnotnull',16,1,1249,12),
    ('attidentity',18,1,1249,15), ('type_spec',25,-1,0,0), ('default_expr',25,-1,0,0))
IDENTITY_FIELDS = metadata(('sequence_name',25,-1,0,0))
GENERATED = {b'(a + 1)', b'("a" + 1)'}


def run(args, **kwargs):
    result = subprocess.run(args, capture_output=True, text=True, timeout=90, **kwargs)
    print('client exit=', result.returncode, flush=True)
    print(result.stdout, flush=True)
    return result


def require_success(args, **kwargs):
    result = run(args, **kwargs)
    assert result.returncode == 0, result.stderr
    return result.stdout


def build(work):
    for source, target in ((HERE / 'reflect.go.txt', 'reflect.go'),
                           (HERE.parent / 'cat14_62/go.mod.txt', 'go.mod'),
                           (HERE.parent / 'cat14_62/go.sum.txt', 'go.sum')):
        shutil.copyfile(source, work / target)
    env = {**ENV, 'GOTOOLCHAIN': 'go1.25.14', 'GOWORK': 'off'}
    binary = work / 'reflect'
    require_success(['go', 'build', '-mod=readonly', '-trimpath', '-o', str(binary), '.'], cwd=work, env=env)
    version = require_success(['go', 'version', '-m', str(binary)], env=env)
    for dependency in ('go1.25.14', 'gorm.io/gorm\tv1.25.12', 'gorm.io/driver/postgres\tv1.5.9',
                       'github.com/jackc/pgx/v5\tv5.5.5'):
        assert dependency in version, dependency
    print('GORM executable SHA-256=' + hashlib.sha256(binary.read_bytes()).hexdigest())
    jar = Path(os.environ['PG_JDBC_42_7_8']).resolve(strict=True)
    require_success([os.environ.get('PG_JAVAC', 'javac'), '-cp', str(jar), '-d', str(work),
                     str(HERE.parent / 'cat14_54/JdbcColumns.java'), str(HERE / 'ReflectDefaults.java')], env=ENV)
    return binary, [os.environ.get('PG_JAVA', 'java'), '-cp', os.pathsep.join(map(str,(work,jar))), 'ReflectDefaults']


def gorm(binary, conn, role, table, denied=False):
    env = {**ENV, 'PGHOST': HOST, 'PGPORT': PORT, 'PGDATABASE': DB, 'PGUSER': role, 'PGSSLMODE': 'disable'}
    result = run([str(binary), table], env=env)
    assert result.returncode == int(denied), result.stderr
    lines = result.stdout.splitlines()
    assert 'Recovery=1' in lines
    assert re.findall(r'^B\tReadyForQuery\t\d+\t ([ITE])$', result.stdout, re.M)[-1] == 'I'
    if denied:
        assert '(SQLSTATE 42501)' in result.stderr and not any(line.startswith('Column=') for line in lines)
    else:
        assert not any(line.startswith('B\tErrorResponse') for line in lines)
    requests = re.findall(r'^F\tParse\t\d+\t "[^"]+" "(.*?)" 0$', result.stdout, re.M | re.S)
    oids = []
    for index, sql in enumerate(requests):
        name = f'cat14_64_{index}'.encode()
        prepared = lib['prepare'](conn, name, sql.encode(), 0, None)
        try:
            assert prepared and lib['status'](prepared) == lib['COMMAND_OK'], sql
        finally:
            lib['clear'](prepared)
        described = lib['describe'](conn, name)
        try:
            assert described and lib['status'](described) == lib['COMMAND_OK'], sql
            oids.append([lib['param_type'](described, n) for n in range(lib['param_count'](described))])
        finally:
            lib['clear'](described)
            closed = lib['close_prepared'](conn, name)
            assert closed and lib['status'](closed) == lib['COMMAND_OK'], sql
            lib['clear'](closed)
    assert oids == ([[], [19,19], []] if denied else [[], [19,19], [19,19,25], [19,19], [19], []]), oids
    origins = {oid.decode(): schema.decode() + '.' + name.decode() for oid, schema, name in query(conn,
        """SELECT c.oid,n.nspname,c.relname FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
        WHERE n.nspname IN ('information_schema','public')""")[1]}
    descriptions = []
    for line in lines:
        if line.startswith('B\tRowDescription\t'):
            payload = line.split('\t', 3)[3].strip()
            fields = re.findall(r'"([^"]+)" (\d+) (-?\d+) (\d+) (-?\d+) (-?\d+) ([01])', payload)
            assert len(fields) == int(payload.split(' ', 1)[0]), line
            descriptions.append(' '.join(
                ':'.join((name if name != 'CURRENT_DATABASE()' else 'current_database',
                          origins.get(source, source), attr, oid, size, mod, fmt))
                for name, source, attr, oid, size, mod, fmt in fields))
    return {
        'sql': requests,
        'parameter_oids': oids,
        'bind': [line.split('\t', 3)[3].strip() for line in lines if line.startswith('F\tBind\t')],
        'simple': [line.split('\t', 3)[3].strip() for line in lines if line.startswith('F\tQuery\t')],
        'descriptions': descriptions,
        'columns': [line for line in lines if line.startswith('Column=')],
        'state': '42501' if denied else '',
    }


def jdbc(java, phase):
    trace = require_success([*java, HOST, PORT, phase], env=ENV)
    sql = re.findall(r'FE=> Parse\(stmt=[^,]+,query="(SELECT \* FROM \(SELECT current_database.*)",oids=\{1043,1043,1043\}\)', trace)
    assert sql and len(set(sql)) == 1 and '<=BE RowDescription(16)' in trace
    binds = re.findall(r'FE=> Bind\(stmt=[^,]+,portal=[^,]+,(\$1=.*?\$3=.*?),type=VARCHAR\)$', trace, re.M)
    assert binds
    assert re.findall(r'<=BE ReadyForQuery\(([ITE])\)', trace)[-1] == 'I'
    # The only spelling normalization is the quote on this lowercase identifier.
    return sql[0], {
        'binds': binds,
        'results': [line.replace('("a" + 1)', '(a + 1)')
                    for line in trace.splitlines() if line.startswith('EVIDENCE ')],
    }


def oid(conn, relation):
    return query(conn, f"SELECT '{relation}'::regclass::oid")[1][0][0]


def wire_rows(conn, name, sql, fields, expected):
    lib['check'](query(conn, sql), fields, expected)
    with lib['statement'](conn, name, sql, fields):
        for fmt in (0, 1):
            rows = [[binary_cell(field, value) for field, value in zip(fields, row)]
                    for row in expected] if fmt else expected
            lib['check'](lib['run_prepared'](conn, name, sql, result_format=fmt),
                         [(*field[:6], fmt) for field in fields], rows)


def binary_cell(field, cell):
    if cell is None:
        return None
    oid_type, size = field[1:3]
    if oid_type in (21, 23, 26):
        return int(cell).to_bytes(size, 'big', signed=oid_type != 26)
    if oid_type == 16:
        return bytes([cell == b't'])
    return b'\0' if oid_type == 18 and cell == b'' else cell


def child(conn, column, default):
    sql = ATTRIBUTES.format(relation='public.orm_child')
    wire_rows(conn, 'child', sql, ATTR_FIELDS, [
        [b'1', b'id', b'20', b'-1', b't', b'a', b'bigint', None],
        [b'2', b'a', b'23', b'-1', b't', b'', b'integer', None],
        [b'3', b'b', b'23', b'-1', b'f', b'', b'integer', None],
        [b'4', column.encode(), b'1043', b'34', b'f', b'', b'character varying(30)',
         f"'{default}'::character varying".encode()],
    ])


def identity(conn, table, mode, type_oid):
    relation = f'public.{table}'
    table_oid = oid(conn, relation)
    attribute = f"""SELECT attname,attidentity,atthasdef FROM pg_catalog.pg_attribute
    WHERE attrelid={int(table_oid)} AND attnum=1"""
    assert query(conn, attribute)[1] == [[b'id', mode, b'f']]
    sql = 'SELECT pg_catalog.pg_get_serial_sequence($1,$2) AS sequence_name'
    with lib['statement'](conn, 'serial', sql, IDENTITY_FIELDS, (25,25)):
        params = (relation.encode(), b'id')
        text = lib['run_prepared'](conn, 'serial', sql, params, (0,0))
        name = text[1][0][0]
        assert name
        lib['check'](text, IDENTITY_FIELDS, [[name]])
        lib['check'](lib['run_prepared'](conn, 'serial', sql, params, (0,0), result_format=1),
                     [(*IDENTITY_FIELDS[0][:6],1)], [[name]])
        lib['check'](lib['run_prepared'](conn, 'serial', sql, (None,b'id'), (0,0)), IDENTITY_FIELDS, [[None]])
    sequence = oid(conn, name.decode())
    assert query(conn, f'SELECT seqrelid,seqtypid FROM pg_catalog.pg_sequence WHERE seqrelid={int(sequence)}')[1] == [
        [sequence, type_oid]]
    assert query(conn, f"""SELECT classid,objid,objsubid,refclassid,refobjid,refobjsubid,deptype
    FROM pg_catalog.pg_depend WHERE objid={int(sequence)} AND classid=1259 AND refclassid=1259""")[1] == [
        [b'1259', sequence, b'0', b'1259', table_oid, b'1', b'i']]
    return sequence


def generated(conn):
    sql = ATTRIBUTES.format(relation='public.orm_generated')
    rows = query(conn, sql)[1]
    expression = rows[1][-1]
    assert expression in GENERATED
    wire_rows(conn, 'generated', sql, ATTR_FIELDS, [
        [b'1', b'a', b'23', b'-1', b'f', b'', b'integer', b'7'],
        [b'2', b'b', b'23', b'-1', b'f', b'', b'integer', expression],
        [b'3', b'plain', b'23', b'-1', b'f', b'', b'integer', None],
    ])
    assert query(conn, STANDARD.format(table='orm_generated'))[1] == [
        [b'a', b'7', b'NO', None, None, b'NEVER', None],
        [b'b', None, b'NO', None, None, b'ALWAYS', expression],
        [b'plain', None, b'NO', None, None, b'NEVER', None],
    ]


def setup():
    with connection(HOST, PORT, BOOT, 'root') as conn:
        for sql in (f'CREATE ROLE {OWNER} LOGIN', f'CREATE ROLE {READER} LOGIN',
                    f'CREATE DATABASE {DB}', f'ALTER DATABASE {DB} OWNER TO {OWNER}'):
            ddl(conn, sql)


def workflow(work):
    binary, java = build(work)
    result = {}
    with connection(HOST, PORT, DB, 'root') as admin:
        query(admin, 'SELECT version()')
        for sql in ('ALTER SCHEMA public OWNER TO root', f'GRANT CONNECT ON DATABASE {DB} TO {READER}',
                    f'GRANT USAGE,CREATE ON SCHEMA public TO {OWNER}', f'GRANT USAGE ON SCHEMA public TO {READER}'):
            ddl(admin, sql)
    with connection(HOST, PORT, DB, OWNER) as a, connection(HOST, PORT, DB, OWNER) as b, connection(HOST, PORT, DB, READER) as reader:
        for conn in (a, b, reader):
            ddl(conn, 'SET search_path TO public,pg_catalog')
            ddl(conn, "SET time_zone = 'UTC'" if PHASE == 'product' else "SET TIME ZONE 'UTC'")
        assert not query(a, RELATION)[1]
        for sql in (
            'CREATE TABLE public.orm_parent (a integer, b integer, PRIMARY KEY (b,a))',
            """CREATE TABLE public.orm_child (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
            a integer NOT NULL, b integer, note varchar(30) DEFAULT 'draft',
            CONSTRAINT orm_fk FOREIGN KEY (b,a) REFERENCES public.orm_parent(b,a))""",
            'CREATE INDEX orm_note_idx ON public.orm_child(note,a)',
            'CREATE TABLE public.orm_by_default (id integer GENERATED BY DEFAULT AS IDENTITY, plain integer)',
            'CREATE TABLE public.orm_generated (a integer DEFAULT 7, b integer GENERATED ALWAYS AS (a+1) STORED, plain integer)',
            """CREATE TABLE public."Orm.Mixed" ("Key.ID" integer GENERATED BY DEFAULT AS IDENTITY,
                 "New.Note" varchar(7) DEFAULT 'dotted')""",
        ):
            ddl(b, sql)
        original = oid(a, 'public.orm_child')
        child(a, 'note', 'draft')
        sequence = identity(a, 'orm_child', b'a', b'20')
        identity(a, 'orm_by_default', b'd', b'23')
        generated(a)
        result['gorm_initial'] = gorm(binary, a, OWNER, 'orm_child')
        result['gorm_generated'] = gorm(binary, a, OWNER, 'orm_generated')
        result['gorm_by_default'] = gorm(binary, a, OWNER, 'orm_by_default')
        result['jdbc_initial'] = jdbc(java, 'initial')
        ddl(b, 'ALTER TABLE public.orm_child RENAME COLUMN note TO label')
        child(a, 'label', 'draft')
        ddl(b, "ALTER TABLE public.orm_child ALTER COLUMN label SET DEFAULT 'ready'")
        child(a, 'label', 'ready')
        assert oid(a, 'public.orm_child') == original and identity(a, 'orm_child', b'a', b'20') == sequence
        assert query(a, f"""SELECT i.indkey FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid=i.indexrelid
        WHERE i.indrelid={int(original)} AND c.relname='orm_note_idx'""")[1] == [[b'4 2']]
        ddl(b, 'INSERT INTO public.orm_child(a) VALUES (1)')
        fields, rows, _ = query(a, 'SELECT id,label FROM public.orm_child')
        assert rows == [[b'1', b'ready']]
        assert fields == [('id',20,8,-1,int(original),1,0), ('label',1043,-1,34,int(original),4,0)]
        result['gorm_ready'] = gorm(binary, a, OWNER, 'orm_child')
        result['jdbc_ready'] = jdbc(java, 'ready')

        for table in ('orm_child', '"Orm.Mixed"'):
            ddl(b, f'GRANT SELECT ON public.{table} TO {READER}')
        assert len(query(reader, STANDARD.format(table='orm_child'))[1]) == 4
        result['gorm_granted'] = gorm(binary, reader, READER, 'orm_child')
        result['jdbc_granted'] = jdbc(java, 'granted')
        for table in ('orm_child', '"Orm.Mixed"'):
            ddl(b, f'REVOKE SELECT ON public.{table} FROM {READER}')
        assert not query(reader, STANDARD.format(table='orm_child'))[1]
        child(reader, 'label', 'ready')
        result['gorm_revoked'] = gorm(binary, reader, READER, 'orm_child', denied=True)
        result['jdbc_revoked'] = jdbc(java, 'revoked')
        ddl(b, 'DROP TABLE public.orm_child')
        query(a, ATTRIBUTES.format(relation='public.orm_child'), lib['FATAL_ERROR'], code='42P01')
        ddl(a, 'BEGIN', state='T')
        query(a, MISSING, lib['FATAL_ERROR'], code='42P01', state='E')
        query(a, 'SELECT 1', lib['FATAL_ERROR'], code='25P02', state='E')
        ddl(a, 'ROLLBACK')
        assert query(a, 'SELECT 1')[1] == [[b'1']]
        assert not query(a, f'SELECT seqrelid FROM pg_catalog.pg_sequence WHERE seqrelid={int(sequence)}')[1]
        assert not query(a, f'SELECT objid FROM pg_catalog.pg_depend WHERE classid=1259 AND objid={int(sequence)}')[1]
        ddl(b, 'CREATE TABLE public.orm_child (replacement integer)')
        assert oid(a, 'public.orm_child') != original
        wire_rows(a, 'rebuilt', ATTRIBUTES.format(relation='public.orm_child'), ATTR_FIELDS,
                  [[b'1', b'replacement', b'23', b'-1', b'f', b'', b'integer', None]])
        result['gorm_rebuilt'] = gorm(binary, a, OWNER, 'orm_child')
        result['jdbc_rebuilt'] = jdbc(java, 'rebuilt')
        for table in ('orm_child', 'orm_generated', 'orm_by_default', 'orm_parent', '"Orm.Mixed"'):
            ddl(b, f'DROP TABLE public.{table}')
    if PHASE == 'product':
        # A native table without a PG owner is independent of the PG-owned ORM fixture.
        with connection(HOST, PORT, 'cat14_64_native', 'root') as native:
            assert query(native, """SELECT attname,attidentity FROM pg_catalog.pg_attribute
            WHERE attrelid='public.orm_native'::regclass::oid AND attnum=1""")[1] == [[b'id', b'']]
    jdbc_sql = {result[key][0] for key in result if key.startswith('jdbc_')}
    assert len(jdbc_sql) == 1, jdbc_sql
    for key in result:
        if key.startswith('jdbc_'):
            result[key] = result[key][1]
    result['jdbc_sql'] = jdbc_sql.pop()
    actual = json.dumps(result, indent=2, sort_keys=True) + '\n'
    if PHASE == 'capture':
        print('SNAPSHOT ' + json.dumps(actual))
    else:
        expected = (HERE / 'postgresql18.snapshot').read_text()
        assert actual == expected, ''.join(difflib.unified_diff(expected.splitlines(True), actual.splitlines(True)))


if PHASE == 'setup':
    setup()
elif PHASE == 'native-generated':
    with connection(HOST, PORT, 'cat14_64_native', 'root') as native:
        query(native, """SELECT adbin FROM pg_catalog.pg_attrdef
        WHERE adrelid='public.orm_native_generated'::regclass::oid""", lib['FATAL_ERROR'], code='0A000')
        assert query(native, 'SELECT 1')[1] == [[b'1']]
elif PHASE in ('capture', 'workflow', 'product'):
    with tempfile.TemporaryDirectory(prefix='cat14-64-clients-') as directory:
        workflow(Path(directory))
else:
    raise ValueError(PHASE)
