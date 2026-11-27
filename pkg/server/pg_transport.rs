// Copyright 2026 AsterSQL.
use crate::conn::TlsState;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// The listener can interrupt a worker without gaining a PostgreSQL I/O path.
pub(crate) struct PgShutdown(TcpStream);

impl PgShutdown {
    pub(crate) fn new(stream: &TcpStream) -> io::Result<Self> {
        stream.try_clone().map(Self)
    }

    pub(crate) fn shutdown(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

pub(crate) enum PgTransport {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
    Closed,
}

impl PgTransport {
    pub(crate) fn upgrade_tls(&mut self, config: Arc<ServerConfig>) -> io::Result<()> {
        // Move the sole PostgreSQL I/O owner before accepting SSLRequest.
        // A failed handshake therefore leaves no stream for an ErrorResponse.
        let Self::Plain(mut stream) = std::mem::replace(self, Self::Closed) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TLS requires a plain stream",
            ));
        };
        let mut connection = ServerConnection::new(config).map_err(io::Error::other)?;
        stream.write_all(b"S")?;
        while connection.is_handshaking() {
            connection.complete_io(&mut stream)?;
        }
        *self = Self::Tls(Box::new(StreamOwned::new(connection, stream)));
        Ok(())
    }

    pub(crate) fn can_write_pg(&self) -> bool {
        !matches!(self, Self::Closed)
    }

    pub(crate) fn tls_state(&self) -> Option<TlsState> {
        let Self::Tls(stream) = self else {
            return None;
        };
        Some(TlsState {
            version: stream.conn.protocol_version()?.into(),
            cipher_suite: stream.conn.negotiated_cipher_suite()?.suite().into(),
        })
    }

    pub(crate) fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.socket()?.peer_addr()
    }

    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket()?.set_read_timeout(timeout)
    }

    pub(crate) fn close(&mut self) {
        if let Self::Tls(stream) = self {
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
        if let Ok(stream) = self.socket() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn socket(&self) -> io::Result<&TcpStream> {
        match self {
            Self::Plain(stream) => Ok(stream),
            Self::Tls(stream) => Ok(stream.get_ref()),
            Self::Closed => Err(io::ErrorKind::NotConnected.into()),
        }
    }

    fn writer(&mut self) -> io::Result<&mut dyn Write> {
        match self {
            Self::Plain(stream) => Ok(stream),
            Self::Tls(stream) => Ok(stream.as_mut()),
            Self::Closed => Err(io::ErrorKind::NotConnected.into()),
        }
    }
}

impl Read for PgTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
            Self::Closed => Err(io::ErrorKind::NotConnected.into()),
        }
    }
}

impl Write for PgTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer()?.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer()?.flush()
    }
}
