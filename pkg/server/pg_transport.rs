// Copyright 2026 AsterSQL.
use crate::conn::TlsState;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::io::{self, IoSlice, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const PG_IO_TIMEOUT: Duration = Duration::from_secs(10);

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
    Plain(PgDeadlineIo),
    Tls(Box<StreamOwned<ServerConnection, PgDeadlineIo>>),
    Closed,
}

pub(crate) struct PgDeadlineIo {
    stream: TcpStream,
    deadline: Option<(Instant, &'static str)>,
}

impl PgDeadlineIo {
    pub(crate) fn new(stream: TcpStream, deadline: Option<Instant>) -> Self {
        Self {
            stream,
            deadline: deadline.map(|at| (at, "PostgreSQL TLS handshake deadline exceeded")),
        }
    }

    pub(crate) fn remaining(&self, now: impl FnOnce() -> Instant) -> io::Result<Option<Duration>> {
        self.deadline
            .map(|(deadline, message)| {
                let now = now();
                if now >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, message));
                }
                Ok(deadline - now)
            })
            .transpose()
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.remaining(Instant::now)?.is_some() {
            self.stream.set_read_timeout(Some(PG_IO_TIMEOUT))?;
            self.stream.set_write_timeout(Some(PG_IO_TIMEOUT))?;
            self.deadline = None;
        }
        Ok(())
    }

    fn set_write_budget(&self) -> io::Result<()> {
        if let Some(remaining) = self.remaining(Instant::now)? {
            self.stream.set_write_timeout(Some(remaining))?;
        }
        Ok(())
    }
}

// rustls can perform multiple socket operations in one blocking I/O call.
// Recompute the timeout at each underlying socket operation.
impl Read for PgDeadlineIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(remaining) = self.remaining(Instant::now)? {
            self.stream.set_read_timeout(Some(remaining))?;
        }
        self.stream.read(buf)
    }
}

impl Write for PgDeadlineIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.set_write_budget()?;
        self.stream.write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.set_write_budget()?;
        self.stream.write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl PgTransport {
    pub(crate) fn begin_authentication(&mut self, deadline: Instant) -> io::Result<()> {
        self.deadline_io()?.deadline =
            Some((deadline, "PostgreSQL authentication deadline exceeded"));
        Ok(())
    }

    pub(crate) fn check_deadline(&mut self) -> io::Result<()> {
        self.deadline_io()?.remaining(Instant::now).map(|_| ())
    }

    pub(crate) fn finish_authentication(&mut self) -> io::Result<()> {
        self.deadline_io()?.finish()
    }

    fn deadline_io(&mut self) -> io::Result<&mut PgDeadlineIo> {
        match self {
            Self::Plain(stream) => Ok(stream),
            Self::Tls(stream) => Ok(&mut stream.sock),
            Self::Closed => Err(io::ErrorKind::NotConnected.into()),
        }
    }

    pub(crate) fn finish_negotiation(&mut self) -> io::Result<()> {
        if let Self::Plain(stream) = self {
            stream.finish()?;
        }
        Ok(())
    }

    pub(crate) fn upgrade_tls(&mut self, mut config: Arc<ServerConfig>) -> io::Result<()> {
        // Move the sole PostgreSQL I/O owner before accepting SSLRequest.
        // A failed handshake therefore leaves no stream for an ErrorResponse.
        let Self::Plain(mut stream) = std::mem::replace(self, Self::Closed) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TLS requires a plain stream",
            ));
        };
        // Libpq offers PostgreSQL ALPN even when TLS follows SSLRequest.
        // Keep the shared SQL TLS configuration intact for other listeners.
        Arc::make_mut(&mut config).alpn_protocols = vec![b"postgresql".to_vec()];
        let mut connection = ServerConnection::new(config).map_err(io::Error::other)?;
        stream.write_all(b"S")?;
        while connection.is_handshaking() {
            connection.complete_io(&mut stream)?;
        }
        stream.finish()?;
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
            Self::Plain(stream) => Ok(&stream.stream),
            Self::Tls(stream) => Ok(&stream.get_ref().stream),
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
        // rustls may return buffered plaintext without touching the socket.
        self.check_deadline()?;
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
            Self::Closed => Err(io::ErrorKind::NotConnected.into()),
        }
    }
}

impl Write for PgTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.check_deadline()?;
        self.writer()?.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_deadline()?;
        self.writer()?.flush()
    }
}
