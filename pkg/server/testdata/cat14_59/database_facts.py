# Copyright 2026 AsterSQL.
"""Original DataGrip requests using real administrator and non-owner connections."""
import json, runpy, sys
from pathlib import Path
root = Path(__file__).resolve().parents[4]
l = runpy.run_path(str(root / 'pkg/server/testdata/cat14_50/libpq.py'))
requests = json.loads((root / 'pkg/server/testdata/cat14_58/requests.json').read_text())['requests']
sqls = {r['number']: r['sql'] for r in requests}
connection, query, ddl = (l[k] for k in ('connection', 'query', 'ddl'))
host, port = sys.argv[1:]
db, reader = ('cat14_59_facts', 'cat14_59_facts_reader')

def diagnostic(conn, sql):
    result = l['execute'](conn, sql.encode())
    code = l['error_field'](result, ord('C'))
    code = code.decode() if code else None
    expected = l['status'](result)
    return (l['observe'](conn, result, 'diagnostic', sql, expected=expected, code=code), code)
with connection(host, port, 'cat14_59_facts_boot', 'root') as admin:
    ddl(admin, "ALTER ROLE root SET astersql.bootstrap_policy TO 'administrator'")
    ddl(admin, 'ALTER LANGUAGE internal OWNER TO root')
    ddl(admin, f'CREATE ROLE {reader} LOGIN')
    ddl(admin, 'CREATE ROLE cat14_59_facts_group')
    ddl(admin, f'GRANT cat14_59_facts_group TO {reader}')
    ddl(admin, f'CREATE DATABASE {db}')
    names = [row[0].decode() for row in query(admin, 'SELECT datname FROM pg_catalog.pg_database')[1]]
    print('BASE_DATABASES', names, flush=True)
    for name in names:
        quoted = '"' + name.replace('"', '""') + '"'
        ddl(admin, f'ALTER DATABASE {quoted} OWNER TO root')
        ddl(admin, f'ALTER DATABASE {quoted} IS_TEMPLATE false')
        ddl(admin, f'ALTER DATABASE {quoted} ALLOW_CONNECTIONS true')
        ddl(admin, f'GRANT CONNECT ON DATABASE {quoted} TO PUBLIC')
        ddl(admin, f"ALTER DATABASE {quoted} SET astersql.legacy_acl_policy TO 'preserve_connect'")
    ddl(admin, f'GRANT CONNECT ON DATABASE {db} TO {reader}')
    ddl(admin, f'REVOKE CONNECT ON DATABASE {db} FROM PUBLIC')
    with connection(host, port, db, reader) as client, connection(host, port, db, 'root') as schema_admin:
        snapshot = query(client, sqls[8])
        rows = snapshot[1]
        assert rows[0][1] == db.encode(), rows
        assert len(rows) == len(names) and {row[1].decode() for row in rows} == set(names)
        assert all((row[2] is None and row[3:] == [b'f', b't', b'root'] for row in rows)), rows
        assert [c[1] for c in snapshot[0]] == [20, 19, 25, 16, 16, 19], snapshot[0]
        with l['statement'](client, 'db_facts', sqls[8], snapshot[0]):
            assert l['run_prepared'](client, 'db_facts', sqls[8])[1] == rows
            binary = l['run_prepared'](client, 'db_facts', sqls[8], result_format=1)
            assert binary[1] == [[int(r[0]).to_bytes(8, 'big'), r[1], None, b'\x00', b'\x01', r[5]] for r in rows]
            ddl(admin, 'CREATE DATABASE cat14_59_facts_added')
            created = l['run_prepared'](client, 'db_facts', sqls[8])[1]
            assert len(created) == len(rows) + 1 and any((r[1] == b'cat14_59_facts_added' for r in created))
            ddl(admin, 'DROP DATABASE cat14_59_facts_added')
            assert l['run_prepared'](client, 'db_facts', sqls[8])[1] == rows
            ddl(admin, f'REVOKE CONNECT ON DATABASE {db} FROM {reader}')
            assert l['run_prepared'](client, 'db_facts', sqls[8])[1] == rows
            privilege = query(client, f"SELECT has_database_privilege('{db}','CONNECT')")
            assert privilege[1] == [[b'f']], privilege
            ddl(admin, f'GRANT CONNECT ON DATABASE {db} TO {reader}')
        outcomes = {}
        for number in (5, 13, 14, 15, 16, 23, 32):
            outcome, code = diagnostic(client, sqls[number])
            outcomes[number] = code
            if code is None:
                with l['statement'](client, f'aux{number}', sqls[number], outcome[0]):
                    assert l['run_prepared'](client, f'aux{number}', sqls[number])[1] == outcome[1]
                    diagnostic_result = l['prepared'](client, f'aux{number}'.encode(), 0, None, None, None, 1)
                    no_binary_acl = number in (16, 32) and any(row[1] is not None for row in outcome[1])
                    binary_result = l['observe'](client, diagnostic_result, 'aux_binary', sqls[number],
                        expected=l['FATAL_ERROR'] if no_binary_acl else l['TUPLES_OK'],
                        code='42883' if no_binary_acl else None)
                    if not no_binary_acl:
                        assert binary_result[0] == [(*field[:-1], 1) for field in outcome[0]]
                        assert len(binary_result[1]) == len(outcome[1])
        declared, declared_code = diagnostic(client, sqls[13] + f" WHERE R.rolname='{reader}'")
        assert declared_code is None and len(declared[1]) == 1
        assert declared[1][0][1:9] == [reader.encode(), b'f', b't', b'f', b'f', b't', b'f', b'-1']
        assert len(query(client, sqls[14])[1]) == 1
        public_before = query(client, "SELECT oid,xmin FROM pg_namespace WHERE nspname='public'")[1]
        for sql in (f"COMMENT ON DATABASE {db} IS '数据库 é'", "COMMENT ON SCHEMA public IS 'schema é'"):
            ddl(schema_admin if 'ON SCHEMA' in sql else admin, sql)
        assert query(client, sqls[8])[1][0][2] == '数据库 é'.encode()
        namespace_sql = next((r['sql'] for r in requests if r.get('target') == 'schema'))
        assert query(client, "SELECT oid,xmin FROM pg_namespace WHERE nspname='public'")[1] == public_before
        assert any((row[2] == b'public' and row[3] == 'schema é'.encode() for row in query(client, namespace_sql)[1]))
        assert query(client, f"SELECT obj_description({int(public_before[0][0])},'pg_namespace') FROM pg_namespace WHERE nspname='public'")[1] == [['schema é'.encode()]]
        assert query(client, f"SELECT obj_description({int(public_before[0][0])},'pg_database') FROM pg_namespace WHERE nspname='public'")[1] == [[None]]
        ddl(schema_admin, 'COMMENT ON SCHEMA public IS NULL')
        assert query(client, "SELECT oid,xmin FROM pg_namespace WHERE nspname='public'")[1] == public_before
        assert query(client, f"SELECT shobj_description({int(rows[0][0])},'pg_database') FROM pg_database WHERE datname='{db}'")[1] == [['数据库 é'.encode()]]
        ddl(admin, f'COMMENT ON DATABASE {db} IS NULL')
        assert query(client, sqls[8])[1] == rows
        ddl(schema_admin, 'CREATE SCHEMA facts_comment_lifecycle')
        ddl(schema_admin, "COMMENT ON SCHEMA facts_comment_lifecycle IS 'old comment'")
        assert any((row[2] == b'facts_comment_lifecycle' and row[3] == b'old comment' for row in query(client, namespace_sql)[1]))
        ddl(schema_admin, 'DROP SCHEMA facts_comment_lifecycle')
        ddl(schema_admin, 'CREATE SCHEMA facts_comment_lifecycle')
        assert any((row[2] == b'facts_comment_lifecycle' and row[3] is None for row in query(client, namespace_sql)[1]))
        ddl(schema_admin, 'DROP SCHEMA facts_comment_lifecycle')
        ddl(admin, f'ALTER DATABASE {db} OWNER TO {reader}')
        ddl(client, f"COMMENT ON DATABASE {db} IS 'owner comment'")
        assert query(client, sqls[8])[1][0][2] == b'owner comment'
        ddl(admin, f'ALTER DATABASE {db} OWNER TO root')
        ddl(admin, f'COMMENT ON DATABASE {db} IS NULL')
        ddl(schema_admin, f'ALTER SCHEMA public OWNER TO {reader}')
        owner_version = query(client, "SELECT oid,xmin FROM pg_namespace WHERE nspname='public'")[1]
        ddl(client, "COMMENT ON SCHEMA public IS 'owner comment'")
        assert query(client, "SELECT oid,xmin FROM pg_namespace WHERE nspname='public'")[1] == owner_version
        ddl(schema_admin, 'ALTER SCHEMA public OWNER TO root')
        ddl(schema_admin, 'COMMENT ON SCHEMA public IS NULL')
        query(client, f"COMMENT ON DATABASE {db} IS 'denied'", expected=l['FATAL_ERROR'], code='42501')
        query(client, "COMMENT ON SCHEMA public IS 'denied'", expected=l['FATAL_ERROR'], code='42501')
        query(client, "ALTER ROLE root SET astersql.bootstrap_policy TO 'administrator'", expected=l['FATAL_ERROR'], code='42501')
        query(client, "ALTER DATABASE mysql SET astersql.legacy_acl_policy TO 'preserve_connect'", expected=l['FATAL_ERROR'], code='42501')
        query(client, 'ALTER LANGUAGE internal OWNER TO root', expected=l['FATAL_ERROR'], code='42501')
        ddl(client, 'BEGIN', 'T')
        query(client, sqls[15], expected=l['FATAL_ERROR'], code='0A000', state='E')
        query(client, 'SELECT 1', expected=l['FATAL_ERROR'], code='25P02', state='E')
        ddl(client, 'ROLLBACK')
        assert query(client, 'SELECT 1')[1] == [[b'1']]
        print('MAIN_DG_DB_PASS', len(rows), 'AUXILIARY_SQLSTATES', outcomes, flush=True)
        assert outcomes == {5: None, 13: None, 14: None, 15: '0A000', 16: None, 23: None, 32: None}, outcomes
