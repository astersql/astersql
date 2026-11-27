# Copyright 2026 AsterSQL.
"""Check which operations write the sequence's pg_class tuple."""
import re


def run(replay, owner, reader_role, cleanup, reference, create_sequence, options):
    lib = replay.lib
    ddl = lib['ddl']
    xid_sql = 'SELECT pg_catalog.txid_current()'

    def writer_xid():
        [[xid]] = lib['query'](owner, xid_sql)[1]
        return int(xid) & 0xffffffff

    def xmin(oid, phase):
        rows = replay.query(f'SELECT xmin FROM pg_catalog.pg_class WHERE oid={int(oid)}')
        [[xid]] = rows
        assert xid is not None and 3 <= int(xid) <= 0xffffffff, (phase, rows)
        lib['record'](phase=phase, sequence_oid=int(oid), xmin=int(xid))
        return xid

    def written_by(phase, previous_xid, observed):
        # The fixture has one catalog writer on a private instance. Bracket
        # standalone DDL with writer XIDs since product DDL is gated in BEGIN.
        next_xid = writer_xid()
        assert int(observed) == previous_xid + 1 < next_xid, (
            phase, previous_xid, observed, next_xid)
        lib['record'](phase=phase, previous_writer_xid=previous_xid,
                      ddl_writer_xid=int(observed), next_writer_xid=next_xid)

    def rollback_ddl(sql, verify):
        ddl(owner, 'BEGIN', 'T')
        try:
            if reference:
                ddl(owner, sql, 'T')
            else:
                lib['query'](owner, sql, expected=lib['FATAL_ERROR'], code='0A000', state='E')
                lib['query'](owner, 'SELECT 1', expected=lib['FATAL_ERROR'], code='25P02', state='E')
            verify()
        finally:
            ddl(owner, 'ROLLBACK')
        assert lib['query'](owner, 'SELECT 1')[1] == [[b'1']]
        verify()

    current_name = 'dg_doc_s'

    def drop_sequence():
        nonlocal current_name
        if current_name is not None:
            ddl(owner, f'DROP SEQUENCE public.{current_name}')
            current_name = None

    rollback_ddl('CREATE SEQUENCE public.cat61_rollback_seq', lambda: check_missing(
        replay, 'cat61_rollback_seq'))
    writer_before = writer_xid()
    ddl(owner, create_sequence)
    cleanup.callback(drop_sequence)
    oid = replay.relation(current_name, 'S')
    nextval = "SELECT pg_catalog.nextval('public.dg_doc_s'::regclass)"

    with replay.prepare(35):
        # Preserve the original request and exercise its Q and extended paths.
        replay.simple(35, replay.namespace)

        def version(phase):
            assert replay.relation(current_name, 'S') == oid
            xid = xmin(oid, phase)
            replay.rows(35, [[xid, oid, current_name.encode(), b'bigint', *options,
                              b'cat61_sequence_owner']])
            return xid

        before = version('create sequence')
        written_by('create sequence', writer_before, before)
        replay.boundaries(35)
        replay.query(nextval, expected=lib['FATAL_ERROR'], code='42501')
        assert lib['query'](owner, nextval)[1] == [[b'7']]
        assert version('owner nextval') == before
        writer_before = writer_xid()
        grant = f'GRANT USAGE ON SEQUENCE public.{current_name} TO {reader_role}'
        ddl(owner, grant)
        granted = version('grant usage')
        written_by('grant usage', writer_before, granted)
        assert granted != before
        # CACHE 5 reserves 7..19 in the owner's session. The reader starts at 22.
        assert replay.query(nextval) == [[b'22']]
        assert version('reader nextval') == granted
        setval = "SELECT pg_catalog.setval('public.dg_doc_s'::regclass,40,false)"
        ddl(owner, 'BEGIN', 'T')
        try:
            assert lib['query'](owner, setval, state='T')[1] == [[b'40']]
            assert version('setval') == granted
            assert lib['query'](owner, nextval, state='T')[1] == [[b'40']]
            assert version('nextval after setval') == granted
        finally:
            ddl(owner, 'ROLLBACK')
        assert lib['query'](owner, nextval)[1] == [[b'43']]
        assert version('allocation after rollback') == granted
        ddl(owner, f'ALTER SEQUENCE public.{current_name} OWNED BY NONE')
        assert version('owned by none') == granted
        writer_before = writer_xid()
        ddl(owner, grant)
        repeated = version('repeat grant usage')
        written_by('repeat grant usage', writer_before, repeated)
        writer_before = writer_xid()
        ddl(owner, f'REVOKE USAGE ON SEQUENCE public.{current_name} FROM {reader_role}')
        revoked = version('revoke usage')
        written_by('revoke usage', writer_before, revoked)
        replay.query(nextval, expected=lib['FATAL_ERROR'], code='42501')

        rename = f'ALTER SEQUENCE public.{current_name} RENAME TO dg_doc_s_renamed'
        # Reference ALTER takes a lock that can block an observer of the whole
        # frozen request. Check the original catalog tuple without opening it.
        def verify_rename_rollback():
            check_missing(replay, 'dg_doc_s_renamed')
            assert xmin(oid, 'rename rollback') == revoked

        rollback_ddl(rename, verify_rename_rollback)
        writer_before = writer_xid()
        ddl(owner, rename)
        current_name = 'dg_doc_s_renamed'
        renamed = version('rename sequence')
        written_by('rename sequence', writer_before, renamed)
        check_missing(replay, 'dg_doc_s')
        if not reference:
            lib['query'](owner, f'ALTER SEQUENCE public.{current_name} RESTART',
                         expected=lib['FATAL_ERROR'], code='0A000')
            assert version('unsupported restart') == renamed
        drop_sequence()
        replay.rows(35, [])

        identity = 'public.cat61_version_identity'
        create_identity = f'CREATE TABLE {identity} (id bigint GENERATED ALWAYS AS IDENTITY)'
        writer_before = writer_xid()
        ddl(owner, create_identity)
        cleanup.callback(ddl, owner, f'DROP TABLE {identity}')
        name = replay.scalar(f"SELECT pg_catalog.pg_get_serial_sequence('{identity}','id')")
        qualified = re.fullmatch(rb'public\.([a-z_][a-z_0-9]*)', name or b'')
        assert qualified is not None, name
        sequence_name = qualified[1].decode()
        identity_oid = replay.relation(sequence_name, 'S')
        assert identity_oid != oid

        def identity_version(phase, start=b'1'):
            assert replay.relation(sequence_name, 'S') == identity_oid
            xid = xmin(identity_oid, phase)
            replay.rows(35, [[xid, identity_oid, qualified[1], b'bigint', start, b'1', b'1',
                              b'9223372036854775807', b'1', b'f', b'cat61_sequence_owner']])
            return xid

        initial = identity_version('create identity sequence')
        written_by('create identity sequence', writer_before, initial)
        ddl(owner, f'INSERT INTO {identity} DEFAULT VALUES')
        assert lib['query'](owner, f'SELECT id FROM {identity}')[1] == [[b'1']]
        assert identity_version('identity allocation') == initial
        ddl(owner, f'ALTER TABLE {identity} ALTER COLUMN id SET GENERATED BY DEFAULT')
        assert identity_version('set generated by default') == initial
        change_start = f'ALTER TABLE {identity} ALTER COLUMN id SET START WITH 12'
        rollback_ddl(change_start, lambda: assert_xmin(xmin, identity_oid, 'identity rollback', initial))
        writer_before = writer_xid()
        ddl(owner, change_start)
        changed = identity_version('set identity start', b'12')
        written_by('set identity start', writer_before, changed)
        writer_before = writer_xid()
        ddl(owner, change_start)
        repeated = identity_version('repeat identity start', b'12')
        written_by('repeat identity start', writer_before, repeated)
        lib['query'](owner, f'ALTER TABLE {identity} ALTER COLUMN id SET MINVALUE 99',
                     expected=lib['FATAL_ERROR'], code='22023')
        assert identity_version('invalid identity bounds', b'12') == repeated
        ddl(owner, f'INSERT INTO {identity} DEFAULT VALUES')
        assert lib['query'](owner, f'SELECT id FROM {identity} ORDER BY id')[1] == [[b'1'], [b'2']]
        assert identity_version('identity allocation after alter', b'12') == repeated


def check_missing(replay, name):
    assert replay.query(
        'SELECT oid FROM pg_catalog.pg_class '
        f"WHERE relname='{name}' AND relnamespace={replay.namespace}"
    ) == [], name


def assert_xmin(xmin, oid, phase, expected):
    assert xmin(oid, phase) == expected, phase
