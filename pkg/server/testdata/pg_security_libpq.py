"""Independent PostgreSQL TLS policy probe driven by the Rust server test."""

import ctypes as c
import ctypes.util
import os
from pathlib import Path
import select
import signal
import socket
import struct
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager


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
    array = text * (len(options) + 1)
    conn = connect(
        array(*(key.encode() for key in options), None),
        array(*(os.fsencode(item) for item in options.values()), None),
        0,
    )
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


def main():
    # Bound PQexec as well as connection setup and the relay's socket reads.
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
