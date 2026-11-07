# Copyright 2026 AsterSQL.
"""Exercise the frozen GORM and pgJDBC reflection requests and shared identities."""
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import struct
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
lib = runpy.run_path(str(HERE.parent / 'cat14_50/libpq.py'))
connection, ddl, query = (lib[k] for k in ('connection', 'ddl', 'query'))
HOST, PORT, BOOT, PHASE = sys.argv[1:]
DB, OWNER, READER = 'cat14_63', 'cat14_63_owner', 'cat14_63_reader'
ENV = {k: v for k, v in os.environ.items() if not k.startswith('PG')}
KEYS = """SELECT conname, contype, conrelid, confrelid, conkey, confkey, conindid
FROM pg_catalog.pg_constraint WHERE conrelid='public.orm_child'::regclass::oid ORDER BY conname;"""
INDEXES = """SELECT i.indexrelid, i.indrelid, i.indkey, i.indisunique, i.indisprimary,
pg_catalog.pg_get_indexdef(i.indexrelid) AS definition FROM pg_catalog.pg_index i
WHERE i.indrelid='public.orm_child'::regclass::oid ORDER BY i.indexrelid;"""
VIEW = """SELECT schemaname, tablename, indexname, tablespace, indexdef FROM pg_catalog.pg_indexes
WHERE schemaname='public' AND tablename='orm_child' ORDER BY indexname;"""
IDENTITY = """SELECT objid, refobjsubid FROM pg_catalog.pg_depend WHERE deptype='i' AND classid=1259
AND refclassid=1259 AND refobjid='public.orm_child'::regclass::oid;"""
COLUMN = """SELECT a.attnum,a.attname,pg_catalog.pg_get_expr(d.adbin,a.attrelid) AS definition
FROM pg_catalog.pg_attribute a LEFT JOIN pg_catalog.pg_attrdef d
ON d.adrelid=a.attrelid AND d.adnum=a.attnum
WHERE a.attrelid='public.orm_child'::regclass::oid AND a.attnum=4;"""
METADATA = lib['metadata']
KEY_FIELDS = METADATA(('conname',19,64,2606,2), ('contype',18,1,2606,4),
    ('conrelid',26,4,2606,9), ('confrelid',26,4,2606,13),
    ('conkey',1005,-1,2606,21), ('confkey',1005,-1,2606,22), ('conindid',26,4,2606,11))
INDEX_FIELDS = METADATA(('indexrelid',26,4,2610,1), ('indrelid',26,4,2610,2),
    ('indkey',22,-1,2610,16), ('indisunique',16,1,2610,5),
    ('indisprimary',16,1,2610,7), ('definition',25,-1,0,0))
ORM_FIELDS = METADATA(('table_name',19,64,1259,2), ('index_name',19,64,1259,2),
    ('non_unique',16,1,2610,5), ('primary',16,1,2610,7), ('column_name',19,64,1249,2))
COUNT_FIELDS = METADATA(('count',20,8,0,0))


def run(args, **kwargs):
    result = subprocess.run(args, text=True, capture_output=True, timeout=90, **kwargs)
    print('client exit=', result.returncode, flush=True)
    print(result.stdout, flush=True)
    if result.returncode:
        raise RuntimeError(result.stderr)
    return result.stdout


def build(work):
    for source, target in ((HERE / 'reflect.go.txt', 'reflect.go'),
                           (HERE.parent / 'cat14_62/go.mod.txt', 'go.mod'),
                           (HERE.parent / 'cat14_62/go.sum.txt', 'go.sum')):
        shutil.copyfile(source, work / target)
    env = {**ENV, 'GOTOOLCHAIN': 'go1.25.14', 'GOWORK': 'off'}
    binary = work / 'reflect'
    run(['go', 'build', '-mod=readonly', '-trimpath', '-o', str(binary), '.'], cwd=work, env=env)
    version = run(['go', 'version', '-m', str(binary)], env=env)
    for expected in ('go1.25.14', 'gorm.io/gorm\tv1.25.12', 'gorm.io/driver/postgres\tv1.5.9',
                     'github.com/jackc/pgx/v5\tv5.5.5'):
        assert expected in version, expected
    print('GORM executable SHA-256=' + hashlib.sha256(binary.read_bytes()).hexdigest(), flush=True)
    jar = Path(os.environ['PG_JDBC_42_7_8']).resolve(strict=True)
    run([os.environ.get('PG_JAVAC', 'javac'), '-cp', str(jar), '-d', str(work),
         str(HERE.parent / 'cat14_55/JdbcKeys.java'), str(HERE / 'ReflectKeys.java')], env=ENV)
    return binary, [os.environ.get('PG_JAVA', 'java'), '-cp', os.pathsep.join(map(str,(work,jar))), 'ReflectKeys']


def gorm(binary, phase, role, key, index, column=None, dotted=False):
    env = {**ENV, 'PGHOST': HOST, 'PGPORT': PORT, 'PGDATABASE': DB, 'PGUSER': role, 'PGSSLMODE': 'disable'}
    trace = run([str(binary), *(['Orm.Mixed'] if dotted else [])], env=env)
    lines = trace.splitlines()
    assert not any(line.startswith('B\tErrorResponse') for line in lines), phase
    assert 'Recovery=1' in lines and re.findall(r'^B\tReadyForQuery\t\d+\t ([ITE])$', trace, re.M)[-1] == 'I'
    requests = re.findall(r'^F\tParse\t\d+\t "[^"]+" "(.*?)" 0$', trace, re.M | re.S)
    frozen = json.loads((HERE / 'gorm-postgresql18.json').read_text())
    assert requests == (frozen[2:] if dotted else frozen), (phase, requests)
    if not dotted:
        for label, expected in {
            'HasConstraint orm_child.orm_child_pkey': key,
            'HasConstraint orm_child.orm_fk': key,
            'HasConstraint orm_child.orm_note_idx': False,
            'HasConstraint orm_parent.orm_parent_pkey': key or phase == 'rebuilt',
            'HasIndex orm_child_pkey': index,
            'HasIndex orm_note_idx': index,
            'HasIndex orm_fk': False,
        }.items():
            assert f'{label}={str(expected).lower()}' in lines, (phase, label)
    assert f'GetIndexes count={int(index)} error=<nil>' in lines, phase
    if index:
        prefix = 'Orm.Mixed.orm_dotted_idx' if dotted else 'orm_child.orm_note_idx'
        columns = [column] if dotted else ['a', column]
        assert any(
            f'Index {prefix} columns=[{" ".join(map(json.dumps, order))}] primary=false/true unique=false/true' in lines
            for order in (columns, list(reversed(columns)))
        ), phase
    return requests


def binary_cell(field, value):
    if value is None:
        return None
    oid = field[1]
    if oid == 26:
        return struct.pack('!I', int(value))
    if oid == 16:
        return b'\x01' if value == b't' else b'\x00'
    if oid in (22, 1005):
        vector = oid == 22
        elements = value.split() if vector else value.strip(b'{}').split(b',')
        return struct.pack('!iiIii', 1, 0, 21, len(elements), int(not vector)) + b''.join(
            struct.pack('!ih', 2, int(element)) for element in elements)
    return value


def probe(conn, name, sql, description):
    result = query(conn, sql)
    lib['check_description'](result, description)
    with lib['statement'](conn, name, sql, description):
        for fmt in (0, 1):
            fields, rows, _ = lib['run_prepared'](conn, name, sql, result_format=fmt)
            assert fields == [(*c[:6], fmt) for c in description]
            expected = [[binary_cell(field, value) for field, value in zip(description, row)]
                        for row in result[1]] if fmt else result[1]
            assert rows == expected, (name, fmt, rows)
    return result[1]


def contract(conn, column):
    child_oid, parent_oid = query(conn, """SELECT oid FROM pg_catalog.pg_class
WHERE relname IN ('orm_child','orm_parent') ORDER BY relname;""")[1]
    child_oid, parent_oid = child_oid[0], parent_oid[0]
    constraints = probe(conn, 'keys', KEYS, KEY_FIELDS)
    indexes = probe(conn, 'indexes', INDEXES, INDEX_FIELDS)
    view_oid = int(query(conn, "SELECT oid FROM pg_catalog.pg_class WHERE relname='pg_indexes' AND relnamespace=11 AND relkind='v';")[1][0][0])
    view_fields = METADATA(*[(n, 25 if i == 5 else 19, -1 if i == 5 else 64, view_oid, i)
                            for i,n in enumerate(('schemaname','tablename','indexname','tablespace','indexdef'),1)])
    view = probe(conn, 'view', VIEW, view_fields)
    if column is None:
        assert not constraints and not indexes and not view and not query(conn, IDENTITY)[1]
        return child_oid, None, None
    primary, foreign = ([r for r in constraints if r[1] == k] for k in (b'p', b'f'))
    assert len(primary) == len(foreign) == 1
    assert primary[0][:-1] == [b'orm_child_pkey',b'p',child_oid,b'0',b'{1}',None]
    assert foreign[0][:-1] == [b'orm_fk',b'f',child_oid,parent_oid,b'{3,2}',b'{2,1}']
    assert b'orm_note_idx' not in [r[0] for r in constraints]
    parent = query(conn,f"SELECT indexrelid,indrelid,indkey FROM pg_catalog.pg_index WHERE indrelid={int(parent_oid)} AND indisprimary;")
    assert parent[1] == [[foreign[0][-1],parent_oid,b'2 1']]
    assert len(indexes) == len(view) == 2
    pk = next(r for r in indexes if r[4] == b't')
    normal = next(r for r in indexes if r[4] == b'f')
    assert pk[:5] == [primary[0][-1],child_oid,b'1',b't',b't']
    assert normal[1:5] == [child_oid,b'4 2',b'f',b'f']
    assert f'({column}, a)'.encode() in normal[5].replace(b'"',b'')
    assert view == [[b'public',b'orm_child',b'orm_child_pkey',None,pk[5]],
                    [b'public',b'orm_child',b'orm_note_idx',None,normal[5]]]
    [(sequence, attnum)] = query(conn, IDENTITY)[1]
    assert attnum == b'1'
    return child_oid, normal[0], sequence


def workflow(work):
    binary, java = build(work)
    def jdbc(phase):
        output = run([*java, HOST, PORT, phase], env=ENV)
        columns = [line for line in output.splitlines() if line.startswith('EVIDENCE COLUMN ')]
        assert columns == (HERE / 'jdbc-fields.snapshot').read_text().splitlines(), phase
    with connection(HOST,PORT,DB,'root') as admin:
        for sql in ('ALTER SCHEMA public OWNER TO root;', f'GRANT CONNECT ON DATABASE {DB} TO {READER};',
                    f'GRANT USAGE,CREATE ON SCHEMA public TO {OWNER};', f'GRANT USAGE ON SCHEMA public TO {READER};'):
            ddl(admin,sql)
    with connection(HOST,PORT,DB,OWNER) as a, connection(HOST,PORT,DB,OWNER) as b:
        ddl(a,'SET search_path=public,pg_catalog;')
        query(a,'SELECT version();')
        gorm(binary,'empty',OWNER,False,False)
        jdbc('empty')
        ddl(b,'CREATE TABLE public.orm_parent (a integer, b integer, PRIMARY KEY (b,a));')
        ddl(b,"""CREATE TABLE public.orm_child (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
a integer NOT NULL, b integer, note varchar(30) DEFAULT 'draft',
CONSTRAINT orm_fk FOREIGN KEY (b,a) REFERENCES public.orm_parent(b,a));""")
        ddl(b,'CREATE INDEX orm_note_idx ON public.orm_child(note,a);')
        oid, idx, seq = contract(a,'note')
        assert query(a,COLUMN)[1][0][:2] == [b'4',b'note']
        assert b"'draft'" in query(a,COLUMN)[1][0][2]
        requests = gorm(binary,'owner',OWNER,True,True,'note')
        for pos,(sql,oids,description) in enumerate(zip(requests, [(19,19,19),(19,19,19),(19,)],
                                                        [COUNT_FIELDS,COUNT_FIELDS,ORM_FIELDS]),1):
            name = f'orm_{pos}'.encode()
            lib['observe'](a, lib['prepare'](a, name, sql.encode(), 0, None), 'PQprepare', sql,
                           expected=lib['COMMAND_OK'], input_oids=[])
            try:
                described = lib['observe'](a, lib['describe'](a, name), 'PQdescribePrepared', sql,
                                           expected=lib['COMMAND_OK'])
                lib['check_description'](described, description, oids)
            finally:
                lib['observe'](a, lib['close_prepared'](a, name), 'PQclosePrepared', sql,
                               expected=lib['COMMAND_OK'])
        jdbc('live')
        ddl(b,'INSERT INTO public.orm_parent(a,b) VALUES (10,20);')
        assert query(b,'INSERT INTO public.orm_child(a,b) VALUES (10,20) RETURNING id,note;')[1] == [[b'1',b'draft']]
        ddl(b,'ALTER TABLE public.orm_child RENAME COLUMN note TO label;')
        assert contract(a,'label') == (oid,idx,seq)
        gorm(binary,'renamed',OWNER,True,True,'label')
        ddl(b,"ALTER TABLE public.orm_child ALTER COLUMN label SET DEFAULT 'ready';")
        assert contract(a,'label') == (oid,idx,seq)
        [(attnum, name, definition)] = query(a,COLUMN)[1]
        assert (attnum,name) == (b'4',b'label') and b"'ready'" in definition
        assert query(b,'INSERT INTO public.orm_child(a,b) VALUES (10,20) RETURNING id,label;')[1] == [[b'2',b'ready']]
        assert query(a,'SELECT id,label FROM public.orm_child ORDER BY id;')[1] == [[b'1',b'draft'],[b'2',b'ready']]
        gorm(binary,'default',OWNER,True,True,'label')
        ddl(b,f'GRANT SELECT ON public.orm_child TO {READER};')
        gorm(binary,'granted',READER,False,True,'label')
        ddl(b,f'REVOKE SELECT ON public.orm_child FROM {READER};')
        gorm(binary,'revoked',READER,False,True,'label')

        ddl(b,'CREATE TABLE public."Orm.Mixed" ("Key.ID" integer PRIMARY KEY);')
        query(b,'CREATE INDEX orm_wrong_idx ON public."Orm.Mixed"("key.id");',
              lib['FATAL_ERROR'],code='42703')
        ddl(b,'CREATE INDEX orm_dotted_idx ON public."Orm.Mixed"("Key.ID");')
        jdbc('dotted')
        gorm(binary,'dotted',OWNER,False,True,'Key.ID',dotted=True)
        ddl(b,f'GRANT SELECT ON public."Orm.Mixed" TO {READER};')
        jdbc('dotted-reader')
        ddl(b,'DROP TABLE public."Orm.Mixed";')
        jdbc('dotted-dropped')
        gorm(binary,'dotted-dropped',OWNER,False,False,dotted=True)
        ddl(b,'CREATE TABLE public."Orm.Mixed" ("New.ID" integer PRIMARY KEY);')
        ddl(b,'CREATE INDEX orm_dotted_idx ON public."Orm.Mixed"("New.ID");')
        jdbc('dotted-rebuilt')
        gorm(binary,'dotted-rebuilt',OWNER,False,True,'New.ID',dotted=True)
        ddl(b,'DROP TABLE public."Orm.Mixed";')

        ddl(b,'DROP TABLE public.orm_child;')
        query(a,KEYS,lib['FATAL_ERROR'],code='42P01')
        ddl(a,'BEGIN;',state='T')
        query(a,KEYS,lib['FATAL_ERROR'],code='42P01',state='E')
        query(a,'SELECT 1;',lib['FATAL_ERROR'],code='25P02',state='E')
        ddl(a,'ROLLBACK;')
        assert query(a,'SELECT 1;')[1] == [[b'1']]
        assert not query(a,f'SELECT oid FROM pg_catalog.pg_class WHERE oid IN ({int(oid)},{int(idx)},{int(seq)});')[1]
        ddl(b,'CREATE TABLE public.orm_child (replacement integer);')
        assert contract(a,None)[0] != oid
        gorm(binary,'rebuilt',OWNER,False,False)
        jdbc('rebuilt')
        ddl(b,'DROP TABLE public.orm_child;')
        ddl(b,'DROP TABLE public.orm_parent;')

        # The generated name is allocated with relation publication and
        # survives table rename even after the original collision disappears.
        ddl(b,'CREATE TABLE public.orm_collision_pkey (value integer);')
        ddl(b,'CREATE TABLE public.orm_collision (id integer PRIMARY KEY);')
        ddl(b,'DROP TABLE public.orm_collision_pkey;')
        ddl(b,'ALTER TABLE public.orm_collision RENAME TO orm_collision_renamed;')
        assert query(a,"SELECT indexname FROM pg_catalog.pg_indexes WHERE tablename='orm_collision_renamed';")[1] == [[b'orm_collision_pkey1']]
        ddl(b,'DROP TABLE public.orm_collision_renamed;')


if PHASE == 'setup':
    with connection(HOST,PORT,BOOT,'root') as admin:
        for sql in (f'CREATE ROLE {OWNER} LOGIN;',f'CREATE ROLE {READER} LOGIN;',
                    f'CREATE DATABASE {DB};',f'ALTER DATABASE {DB} OWNER TO {OWNER};'):
            ddl(admin,sql)
elif PHASE == 'workflow':
    with tempfile.TemporaryDirectory(prefix='cat14_63_clients.') as directory:
        workflow(Path(directory))
else:
    raise ValueError(PHASE)
