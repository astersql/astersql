"""Independent PostgreSQL TLS and SCRAM probe driven by the Rust server test."""

import base64
import ctypes as c
import ctypes.util
import hashlib
import hmac
import os
from pathlib import Path
import re
import secrets
import select
import signal
import socket
import struct
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager


REFERENCE_DSN = os.environ.get("PG18_REFERENCE_DSN")
REFERENCE_PASSFILE = os.environ.get("PGPASSFILE")
library = os.environ.get("PG_LIBPQ_LIBRARY")
if not library:
    library = (
        "/opt/homebrew/opt/libpq/lib/libpq.dylib"
        if sys.platform == "darwin"
        else ctypes.util.find_library("pq")
    )
assert library, "install libpq 18 or set PG_LIBPQ_LIBRARY"
# Ambient connection settings (such as PGSERVICE) must not affect the probe.
for name in list(os.environ):
    if name.startswith("PG"):
        del os.environ[name]
pq = c.CDLL(library)


def api(name, result, *args):
    fn = getattr(pq, name)
    fn.restype, fn.argtypes = result, args
    return fn


ptr, text, integer = c.c_void_p, c.c_char_p, c.c_int
version = api("PQlibVersion", integer)
assert 180000 <= version() < 190000, "the probe requires libpq 18"
connect = api("PQconnectdbParams", ptr, c.POINTER(text), c.POINTER(text), integer)
finish = api("PQfinish", None, ptr)
status = api("PQstatus", integer, ptr)
error = api("PQerrorMessage", text, ptr)
ssl_in_use = api("PQsslInUse", integer, ptr)
protocol_version = api("PQfullProtocolVersion", integer, ptr)
transaction_status = api("PQtransactionStatus", integer, ptr)
execute = api("PQexec", ptr, ptr, text)
clear = api("PQclear", None, ptr)
result_status = api("PQresultStatus", integer, ptr)
rows = api("PQntuples", integer, ptr)
columns = api("PQnfields", integer, ptr)
field_type = api("PQftype", c.c_uint, ptr, integer)
is_null = api("PQgetisnull", integer, ptr, integer, integer)
value = api("PQgetvalue", text, ptr, integer, integer)

connect_start = api("PQconnectStartParams", ptr, c.POINTER(text), c.POINTER(text), integer)
connect_poll = api("PQconnectPoll", integer, ptr)
socket_fd = api("PQsocket", integer, ptr)
trace = api("PQtrace", None, ptr, ptr)
untrace = api("PQuntrace", None, ptr)
trace_flags = api("PQsetTraceFlags", None, ptr, integer)
error_field = api("PQresultErrorField", text, ptr, integer)
field_name = api("PQfname", text, ptr, integer)
field_size = api("PQfsize", integer, ptr, integer)
field_modifier = api("PQfmod", integer, ptr, integer)
field_format = api("PQfformat", integer, ptr, integer)
server_version = api("PQserverVersion", integer, ptr)
parameter_status = api("PQparameterStatus", text, ptr, text)
encrypt_password_conn = api("PQencryptPasswordConn", ptr, ptr, text, text, text)
free_pq = api("PQfreemem", None, ptr)


class ConnectionOption(c.Structure):
    _fields_ = [
        ("keyword", text), ("envvar", text), ("compiled", text), ("value", text),
        ("label", text), ("display", text), ("display_size", integer),
    ]


connection_info = api("PQconninfo", c.POINTER(ConnectionOption), ptr)
free_connection_info = api("PQconninfoFree", None, c.POINTER(ConnectionOption))
TRACE_LINE = re.compile(rb"^([FB])\t(?:\d+|NN)\t(\w+)([^\r\n]*)$", re.MULTILINE)


CERTIFICATE_ERRORS = {
    "untrusted-ca": b"certificate verify failed",
    "wrong-hostname": b"does not match host name",
    "missing-intermediate": b"certificate verify failed",
    # OpenSSL-backed libpq can report chain and validity failures identically.
    "expired-leaf": b"certificate verify failed",
}
SSL_REQUEST = struct.pack("!II", 8, 80877103)


@contextmanager
def connection(port, protocol, ca, host="localhost", mode="verify-full"):
    options = {
        "host": host,
        "hostaddr": "127.0.0.1",
        "port": str(port),
        "user": "root",
        "dbname": "test",
        "sslmode": mode,
        "sslrootcert": str(ca),
        "sslcertmode": "disable",
        "sslnegotiation": "postgres",
        "gssencmode": "disable",
        "min_protocol_version": protocol,
        "max_protocol_version": protocol,
        "connect_timeout": "5",
        "passfile": str(ca.with_name("unused-passfile")),
    }
    conn = connect(*connection_params(list(options.items())), 0)
    assert conn, "libpq returned no connection handle"
    try:
        yield conn
    finally:
        finish(conn)


def trusted_connection(port, protocol, ca):
    with connection(port, protocol, ca) as conn:
        if status(conn) != 0:
            diagnostic = error(conn).lower()
            assert b"ssl support is not compiled in" not in diagnostic, (
                "the selected libpq was built without SSL support"
            )
            assert b"no application protocol" not in diagnostic, (
                "the server rejected the PostgreSQL TLS ALPN"
            )
        assert status(conn) == 0, "trusted verify-full connection failed"
        assert ssl_in_use(conn) == 1, "startup did not use TLS"
        assert protocol_version(conn) == {"3.0": 30000, "3.2": 30002}[protocol]
        assert transaction_status(conn) == 0, "connection did not become idle"
        result = execute(conn, b"SELECT 1")
        assert result, "libpq returned no result handle"
        try:
            assert result_status(result) == 2, "encrypted query failed"
            assert (rows(result), columns(result)) == (1, 1)
            assert (field_type(result, 0), is_null(result, 0, 0), value(result, 0, 0)) == (
                23, 0, b"1"
            )
        finally:
            clear(result)
        assert transaction_status(conn) == 0
    return "verify-full, TLS startup, idle, SELECT 1 (OID 23), closed"


def reject_certificate(port, protocol, directory, case):
    ca = directory / ("other-root.pem" if case == "untrusted-ca" else "root.pem")
    host = "wrong.test" if case == "wrong-hostname" else "localhost"
    with connection(port, protocol, ca, host=host) as conn:
        assert status(conn) == 1, "libpq accepted an invalid certificate"
        assert CERTIFICATE_ERRORS[case] in error(conn).lower(), (
            "libpq did not report the expected certificate validation failure"
        )
    return "verify-full rejected the certificate before PostgreSQL startup"


def receive(sock, size):
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        assert chunk, "unexpected EOF during SSL negotiation"
        data.extend(chunk)
    return bytes(data)


def reject_plaintext(upstream_port, protocol, ca, mode):
    def run_client(port):
        with connection(port, protocol, ca, mode=mode) as conn:
            assert status(conn) == 1, "libpq connected after SSL refusal"
            assert b"server does not support ssl" in error(conn).lower(), (
                "libpq did not report SSL refusal"
            )

    # Relay only the negotiation to the actual no-TLS listener. Keep the
    # observer open until libpq is done so a retry cannot go unnoticed.
    with socket.socket() as observer, ThreadPoolExecutor(max_workers=1) as client:
        observer.bind(("127.0.0.1", 0))
        observer.listen()
        observer.settimeout(5)
        result = client.submit(run_client, observer.getsockname()[1])
        downstream, _ = observer.accept()
        with downstream, socket.create_connection(("127.0.0.1", upstream_port), 5) as upstream:
            downstream.settimeout(5)
            request = receive(downstream, len(SSL_REQUEST))
            assert request == SSL_REQUEST, "libpq did not start with SSLRequest"
            upstream.sendall(request)
            response = receive(upstream, 1)
            assert response == b"N", "the no-TLS server did not refuse SSL"
            downstream.sendall(response)
            assert downstream.recv(1) == b"", "libpq sent plaintext after SSL refusal"
        result.result(timeout=5)
        assert not select.select([observer], [], [], 0)[0], "libpq retried after SSL refusal"
    return f"{mode}: SSLRequest, N, EOF, no retry"


def libc_api(name, result, *args):
    function = getattr(c.CDLL(None), name)
    function.restype, function.argtypes = result, args
    return function


open_memstream = libc_api("open_memstream", ptr, c.POINTER(ptr), c.POINTER(c.c_size_t))
flush_stream = libc_api("fflush", integer, ptr)
close_stream = libc_api("fclose", integer, ptr)
free_buffer = libc_api("free", None, ptr)


# A public RFC 7677 fixture is imported by the target's shared account path.
SCRAM_FIXTURE_PASSWORD = "pencil"
AUTH_STEPS = [
    ("B", "AuthenticationSASL"),
    ("F", "SASLInitialResponse"),
    ("B", "AuthenticationSASLContinue"),
    ("F", "SASLResponse"),
]
SSL_START = [("F", "SSLRequest"), ("B", "SSLResponse"), ("F", "StartupMessage")]
SCRAM_FINAL = SSL_START + AUTH_STEPS + [("B", "AuthenticationSASLFinal")]
SIGNATURE_ERRORS = {
    "wrong-value": (b"incorrect server signature", "incorrect signature"),
    "wrong-length": (b"malformed SCRAM message (invalid server signature)", "invalid signature format"),
    "invalid-base64": (b"malformed SCRAM message (invalid server signature)", "invalid signature format"),
}
QUERY_STEPS = [
    ("F", "Query"), ("B", "RowDescription"), ("B", "DataRow"),
    ("B", "CommandComplete"), ("B", "ReadyForQuery"),
]


def connection_params(options):
    array = text * (len(options) + 1)
    return (
        array(*(key.encode() for key, _ in options), None),
        array(*(os.fsencode(item) for _, item in options), None),
    )


@contextmanager
def traced_connection(options):
    buffer, size = ptr(), c.c_size_t()
    stream = open_memstream(c.byref(buffer), c.byref(size))
    assert stream, "could not open an in-memory libpq trace"
    conn = None
    try:
        conn = connect_start(*connection_params(options), 0)
        assert conn, "libpq returned no connection handle"
        trace(conn, stream)
        # libpq regression mode suppresses SCRAM payloads and backend keys.
        trace_flags(conn, 3)
        direction = 2  # PGRES_POLLING_WRITING before the initial poll.
        while direction in (1, 2):
            fd = socket_fd(conn)
            if fd < 0:
                break
            readable, writable, _ = select.select(
                [fd] if direction == 1 else [], [fd] if direction == 2 else [], [], 5,
            )
            assert readable or writable, "libpq startup timed out"
            direction = connect_poll(conn)

        def snapshot():
            assert flush_stream(stream) == 0, "could not flush libpq trace"
            raw = c.string_at(buffer, size.value)
            return [
                (peer.decode(), message.decode(), detail)
                for peer, message, detail in TRACE_LINE.findall(raw)
            ]

        yield conn, snapshot
    finally:
        if conn:
            untrace(conn)
            finish(conn)
        close_stream(stream)
        free_buffer(buffer)


def scram_options(protocol, case, user, database, password):
    return [
        ("dbname", database), ("user", user), ("password", password),
        ("sslmode", "verify-full"), ("sslcertmode", "disable"),
        ("sslnegotiation", "postgres"), ("gssencmode", "disable"),
        ("min_protocol_version", protocol), ("max_protocol_version", protocol),
        ("channel_binding", "require" if case == "binding-required" else "disable"),
        ("require_auth", "scram-sha-256"), ("connect_timeout", "5"),
    ]


def checked_query(conn, sql, expected_status):
    result = execute(conn, sql)
    assert result, "libpq returned no result handle"
    if result_status(result) != expected_status:
        state = error_field(result, ord("C"))
        clear(result)
        state = state.decode() if state and re.fullmatch(rb"[0-9A-Z]{5}", state) else "none"
        raise AssertionError(f"SQL failed, SQLSTATE={state}")
    return result


def query_row(conn, sql, length):
    result = checked_query(conn, sql, 2)
    try:
        assert (rows(result), columns(result)) == (1, length), "unexpected result shape"
        return tuple(
            (
                value(result, 0, column), is_null(result, 0, column),
                field_name(result, column), field_type(result, column), field_size(result, column),
                field_modifier(result, column), field_format(result, column),
            )
            for column in range(length)
        )
    finally:
        clear(result)


def inspect_scram(side, protocol, case, user, options, hold_open=False):
    with traced_connection(options) as (conn, snapshot):
        if case in SIGNATURE_ERRORS:
            assert status(conn) == 1, "libpq accepted an invalid server signature"
            assert transaction_status(conn) == 4, "rejected connection became usable"
            messages = snapshot()
            order = [(peer, msg) for peer, msg, _ in messages]
            assert order == SCRAM_FINAL, f"unexpected TLS/SCRAM rejection order: {order}"
            expected, category = SIGNATURE_ERRORS[case]
            assert expected in error(conn), "libpq did not report the expected signature error"
            result = f"verify-full, {category}, SQLSTATE=N/A (client rejection), no ready/query"
        elif case == "wrong-password" or (case == "binding-required" and side == "target"):
            assert status(conn) == 1, "libpq accepted a rejected login"
            messages = snapshot()
            if case == "wrong-password":
                assert [(peer, msg) for peer, msg, _ in messages] == (
                    SSL_START + AUTH_STEPS + [("B", "ErrorResponse")]
                ), "wrong-password login advanced past SCRAM proof or did not reach it"
                assert re.search(rb' C "28P01"(?: |$)', messages[-1][2]), (
                    "wrong-password login did not report SQLSTATE 28P01"
                )
                state = "28P01"
            else:
                # libpq 18 rejects the mechanism before tracing AuthenticationSASL.
                assert [(peer, msg) for peer, msg, _ in messages] == SSL_START, (
                    "channel binding rejection sent an unexpected authentication response"
                )
                assert b"server did not offer an authentication method that supports channel binding" in error(conn), (
                    "libpq did not diagnose missing channel binding support"
                )
                state = "none (client rejected mechanism)"
            result = f"rejected, SQLSTATE={state}, no ready/query"
        else:
            assert status(conn) == 0, "verified SCRAM login failed"
            assert ssl_in_use(conn) == 1, "login did not use TLS"
            assert protocol_version(conn) == {"3.0": 30000, "3.2": 30002}[protocol]
            assert transaction_status(conn) == 0, "login did not become idle"
            identity, = query_row(conn, b"SELECT current_user", 1)
            row = query_row(conn, b"SELECT id, CAST(NULL AS integer) AS missing FROM public.auth_probe", 2)
            assert identity == (user.encode(), 0, b"current_user", 19, 64, -1, 0), (
                f"unexpected current_user scalar: {identity!r}"
            )
            assert row == (
                (b"1", 0, b"id", 23, 4, -1, 0),
                (b"", 1, b"missing", 23, 4, -1, 0),
            ), f"unexpected authorized row: {row!r}"
            assert transaction_status(conn) == 0, "query did not return to idle"
            messages = snapshot()
            order = [(peer, msg) for peer, msg, _ in messages]
            # libpq 18 does not print AuthenticationOk; successful PQconnectPoll
            # requires accepting that message before processing ReadyForQuery.
            prefix = SCRAM_FINAL
            assert order[:len(prefix)] == prefix, f"unexpected TLS/SCRAM message order: {order}"
            assert order[-12:] == [
                ("B", "BackendKeyData"), ("B", "ReadyForQuery"),
            ] + QUERY_STEPS * 2, f"unexpected startup or query completion order: {order}"
            parameters = order[len(prefix):-12]
            assert parameters and all(step == ("B", "ParameterStatus") for step in parameters)
            for _, msg, detail in messages:
                if msg == "ReadyForQuery":
                    assert detail.strip() == b"I", "unexpected ReadyForQuery transaction state"
            mechanism = b"SCRAM-SHA-256-PLUS" if case == "binding-required" else b"SCRAM-SHA-256"
            assert messages[4][2].split()[0] == b'"' + mechanism + b'"', "unexpected SCRAM mechanism"
            result = (
                f"build={parameter_status(conn, b'server_version').decode()}, "
                f"verify-full, {mechanism.decode()}, "
                f"(value, NULL flag, name, OID, size, typmod, format)={identity!r},{row!r}"
            )
        assert messages[1][2].strip() == b"S", "server did not accept SSLRequest"
        sequence = ">".join(msg for _, msg, _ in messages)
        print(f"libpq {version()} {side} protocol {protocol} {case}: {result}; {sequence}", flush=True)
        if hold_open:
            # Keep each successful PG session alive while Rust reads on the same Server's MySQL connection.
            sys.stdin.readline()


def reference_scram():
    assert REFERENCE_DSN, "PG18_REFERENCE_DSN must select a TLS-enabled PostgreSQL 18.6 reference"
    # The DSN is expanded by libpq. Diagnostics below use only allowlisted fields.
    options = [("dbname", REFERENCE_DSN)]
    if REFERENCE_PASSFILE:
        options.append(("passfile", REFERENCE_PASSFILE))
    options.extend([("sslmode", "verify-full"), ("gssencmode", "disable"), ("connect_timeout", "5")])

    def open_reference(params):
        conn = connect(*connection_params(params), 1)
        assert conn, "libpq returned no reference handle"
        return conn

    def command(conn, sql):
        clear(checked_query(conn, sql.encode(), 1))

    admin = open_reference(options)
    role = "pg20_" + secrets.token_hex(8)
    database = role + "_db"
    temporary_password = secrets.token_hex(24)
    role_created = database_created = False
    try:
        assert status(admin) == 0 and ssl_in_use(admin) == 1, "reference admin verify-full connection failed"
        assert server_version(admin) == 180006, "reference must be exactly PostgreSQL 18.6"
        build, = query_row(admin, b"SELECT version()", 1)
        print(f"libpq {version()} reference build: {build[0].decode()}", flush=True)
        command(admin, "SET password_encryption = 'scram-sha-256'")
        command(admin, f"CREATE ROLE {role} LOGIN PASSWORD '{temporary_password}'")
        role_created = True
        command(admin, f"CREATE DATABASE {database}")
        database_created = True
        command(admin, f"REVOKE CONNECT ON DATABASE {database} FROM PUBLIC")
        command(admin, f"GRANT CONNECT ON DATABASE {database} TO {role}")
        owner = open_reference(options + [("dbname", database)])
        try:
            assert status(owner) == 0, "could not connect to the isolated reference database"
            command(owner, "CREATE TABLE public.auth_probe (id integer)")
            command(owner, "INSERT INTO public.auth_probe VALUES (1)")
            command(owner, "REVOKE USAGE ON SCHEMA public FROM PUBLIC")
            command(owner, f"GRANT USAGE ON SCHEMA public TO {role}")
            command(owner, f"GRANT SELECT ON TABLE public.auth_probe TO {role}")
        finally:
            finish(owner)

        settings = connection_info(admin)
        assert settings, "could not obtain reference connection options"
        try:
            location = []
            for option in settings:
                if not option.keyword:
                    break
                if option.keyword in (b"host", b"hostaddr", b"port", b"sslrootcert") and option.value:
                    location.append((option.keyword.decode(), option.value))
        finally:
            free_connection_info(settings)

        for protocol in ("3.0", "3.2"):
            for case in ("success", "wrong-password", "binding-required", "recovery"):
                password = temporary_password + "0" if case == "wrong-password" else temporary_password
                inspect_scram("reference", protocol, case, role, location + scram_options(
                    protocol, case, role, database, password,
                ))
    finally:
        try:
            if database_created:
                command(admin, f"DROP DATABASE {database}")
        finally:
            try:
                if role_created:
                    command(admin, f"DROP ROLE {role}")
            finally:
                finish(admin)
    print("reference temporary database and role removed", flush=True)


def target_scram_options(protocol, case, port, ca, user, database):
    password = SCRAM_FIXTURE_PASSWORD + "0" if case == "wrong-password" else SCRAM_FIXTURE_PASSWORD
    location = [("host", "localhost"), ("hostaddr", "127.0.0.1"), ("port", port), ("sslrootcert", ca)]
    return location + scram_options(protocol, case, user, database, password)


def scram_main(args):
    if args == ["reference"]:
        reference_scram()
        return
    side, protocol, case, port, ca, user, database = args
    assert side == "target"
    inspect_scram(side, protocol, case, user, target_scram_options(
        protocol, case, port, ca, user, database,
    ), hold_open=True)


def signature_main(args):
    protocol, case, port, ca, user, database = args
    assert case in SIGNATURE_ERRORS or case == "recovery"
    inspect_scram("target", protocol, case, user, target_scram_options(
        protocol, case, port, ca, user, database,
    ))


# Input, expected derivation bytes, and a distinct input that must fail.
# The two fallback negatives model silent normalization and lossy UTF-8 repair.
PASSWORD_BYTES = {
    "ascii": (b"ascii-password", b"ascii-password", b"wrong-password"),
    "saslprep-mapping": (b"caf\xc3\xa9\xc2\xa0\xc2\xad", b"caf\xc3\xa9 ", b"caf\xc3\xa9"),
    "saslprep-prohibited": (b"x\xc2\xa0\x07", b"x\xc2\xa0\x07", b"x \x07"),
    "invalid-utf8": (b"x\xff", b"x\xff", b"x\xef\xbf\xbd"),
}


def password_bytes_main(args):
    signal.alarm(20)
    action, name, user, *location = args
    password, expected_bytes, wrong = PASSWORD_BYTES[name]
    if action == "derive":
        assert not location
        # An explicit algorithm makes this call independent of any server.
        # Use a failed, local parse-only handle so libpq can hold diagnostics.
        conn = connect_start(*connection_params([("dbname", "invalid_option_for_probe=1")]), 1)
        assert conn, "libpq returned no handle for verifier derivation"
        try:
            assert socket_fd(conn) < 0, "verifier generation unexpectedly opened a socket"
            encrypted = encrypt_password_conn(conn, password, user.encode(), b"scram-sha-256")
            assert encrypted, "libpq verifier derivation failed"
            try:
                verifier = c.string_at(encrypted)
            finally:
                free_pq(encrypted)
        finally:
            finish(conn)

        mechanism, params, keys = verifier.split(b"$")
        assert mechanism == b"SCRAM-SHA-256", "unexpected verifier mechanism"
        rounds, salt = params.split(b":")
        stored_key, server_key = (base64.b64decode(key, validate=True) for key in keys.split(b":"))
        salted = hashlib.pbkdf2_hmac(
            "sha256", expected_bytes, base64.b64decode(salt, validate=True), int(rounds),
        )
        client = hmac.digest(salted, b"Client Key", "sha256")
        assert hmac.compare_digest(hashlib.sha256(client).digest(), stored_key), "stored key byte mismatch"
        assert hmac.compare_digest(hmac.digest(salted, b"Server Key", "sha256"), server_key), (
            "server key byte mismatch"
        )
        # Captured by the Rust parent solely for importing the isolated test role.
        sys.stdout.buffer.write(verifier)
        return

    assert action == "login"
    protocol, case, port, ca, database = location
    assert case in ("success", "wrong-password", "recovery")
    location = [("host", "localhost"), ("hostaddr", "127.0.0.1"), ("port", port), ("sslrootcert", ca)]
    inspect_scram(name, protocol, case, user, location + scram_options(
        protocol, case, user, database, wrong if case == "wrong-password" else password,
    ))


def interrupted(_signum, _frame):
    raise AssertionError("libpq probe interrupted or timed out")


def main():
    # Bound PQexec as well as connection setup and the relay's socket reads.
    if sys.argv[1] == "password-bytes":
        password_bytes_main(sys.argv[2:])
        return
    if sys.argv[1] == "scram":
        for sig in (signal.SIGALRM, signal.SIGINT, signal.SIGTERM):
            signal.signal(sig, interrupted)
        signal.alarm(45 if sys.argv[2:] == ["reference"] else 20)
        try:
            scram_main(sys.argv[2:])
        except AssertionError as failure:
            sys.exit(str(failure) or "libpq SCRAM assertion failed")
        finally:
            signal.alarm(0)
        return
    if sys.argv[1] == "signature":
        # The OS must terminate the process even if libpq blocks inside PQexec.
        signal.alarm(20)
        try:
            signature_main(sys.argv[2:])
        except AssertionError as failure:
            sys.exit(str(failure) or "libpq signature assertion failed")
        finally:
            signal.alarm(0)
        return
    signal.alarm(20)
    mode, protocol, case, tls_port, plain_port, path = sys.argv[1:]
    assert mode == "tls"
    directory = Path(path)
    ca = directory / "root.pem"
    if case == "trusted":
        evidence = trusted_connection(int(tls_port), protocol, ca)
    elif case in CERTIFICATE_ERRORS:
        evidence = reject_certificate(int(tls_port), protocol, directory, case)
    else:
        assert case in ("refuse-require", "refuse-verify-full")
        evidence = reject_plaintext(int(plain_port), protocol, ca, case.removeprefix("refuse-"))
    print(f"libpq {version()} protocol {protocol} {case}: {evidence}")


if __name__ == "__main__":
    main()
