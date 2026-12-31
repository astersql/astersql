// Copyright 2026 AsterSQL.
use crate::conn::TlsState;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::io::{self, IoSlice, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const PG_IO_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const PG_RESPONSE_WRITE_CANCEL_SLICE: Duration = Duration::from_millis(25);
pub(crate) const PG_TOTAL_SEND_DEADLINE_EXCEEDED: &str =
    "PostgreSQL response total send deadline exceeded";

pub(crate) fn is_total_send_deadline_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::TimedOut && error.to_string() == PG_TOTAL_SEND_DEADLINE_EXCEEDED
}

/// The listener can interrupt a worker without gaining a PostgreSQL I/O path.
pub(crate) struct PgShutdown(TcpStream);

impl PgShutdown {
    pub(crate) fn new(stream: &TcpStream) -> io::Result<Self> {
        stream.try_clone().map(Self)
    }

    pub(crate) fn shutdown(&self) {
        if let Err(error) = self.0.shutdown(Shutdown::Both)
            && error.kind() == io::ErrorKind::NotConnected
        {
            let _ = self.0.shutdown(Shutdown::Read);
            let _ = self.0.shutdown(Shutdown::Write);
        }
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
    write_deadline: Option<(Instant, &'static str)>,
    write_slice_cap: Option<Duration>,
    framing_broken: bool,
}

impl PgDeadlineIo {
    pub(crate) fn new(stream: TcpStream, deadline: Option<Instant>) -> Self {
        Self::with_deadline(
            stream,
            deadline.map(|at| (at, "PostgreSQL TLS handshake deadline exceeded")),
        )
    }

    pub(crate) fn with_deadline(
        stream: TcpStream,
        deadline: Option<(Instant, &'static str)>,
    ) -> Self {
        Self {
            stream,
            deadline,
            write_deadline: None,
            write_slice_cap: None,
            framing_broken: false,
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

    pub(crate) fn remaining_write(
        &self,
        now: impl FnOnce() -> Instant,
    ) -> io::Result<Option<Duration>> {
        let now = now();
        let mut min_remaining: Option<Duration> = None;
        for (deadline, message) in [self.deadline, self.write_deadline].into_iter().flatten() {
            if now >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, message));
            }
            let remaining = deadline - now;
            min_remaining = Some(match min_remaining {
                Some(current) => current.min(remaining),
                None => remaining,
            });
        }
        Ok(min_remaining)
    }

    fn set_deadline(&mut self, deadline: Instant, message: &'static str) -> io::Result<()> {
        self.deadline = Some((deadline, message));
        let remaining = self
            .remaining(Instant::now)?
            .expect("deadline was just installed");
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.set_write_timeout(Some(remaining))?;
        Ok(())
    }

    fn set_write_deadline(&mut self, deadline: Instant, message: &'static str) -> io::Result<()> {
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        self.write_deadline = Some((deadline, message));
        let remaining = self
            .remaining_write(|| now)?
            .expect("write deadline was just installed");
        self.stream
            .set_write_timeout(Some(remaining.min(PG_IO_TIMEOUT)))?;
        Ok(())
    }

    fn clear_write_deadline(&mut self) {
        self.write_deadline = None;
        self.write_slice_cap = None;
        if self.deadline.is_none() {
            let _ = self.stream.set_write_timeout(Some(PG_IO_TIMEOUT));
        }
    }

    fn set_write_slice_cap(&mut self, slice: Option<Duration>) -> io::Result<()> {
        self.write_slice_cap = slice;
        if let Some(remaining) = self.remaining_write(Instant::now)? {
            let cap = slice.map_or(PG_IO_TIMEOUT, |s| s.min(PG_IO_TIMEOUT));
            self.stream.set_write_timeout(Some(remaining.min(cap)))?;
        } else if self.deadline.is_none() {
            let timeout = slice.map_or(PG_IO_TIMEOUT, |s| s.min(PG_IO_TIMEOUT));
            self.stream.set_write_timeout(Some(timeout))?;
        }
        Ok(())
    }

    fn clear_write_slice_cap(&mut self) {
        self.write_slice_cap = None;
        if let Ok(Some(remaining)) = self.remaining_write(Instant::now) {
            let _ = self
                .stream
                .set_write_timeout(Some(remaining.min(PG_IO_TIMEOUT)));
        } else if self.deadline.is_none() && self.write_deadline.is_none() {
            let _ = self.stream.set_write_timeout(Some(PG_IO_TIMEOUT));
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.remaining(Instant::now)?.is_some() {
            self.stream.set_read_timeout(Some(PG_IO_TIMEOUT))?;
            self.stream.set_write_timeout(Some(PG_IO_TIMEOUT))?;
            self.deadline = None;
        }
        Ok(())
    }

    fn set_write_budget(&self) -> io::Result<bool> {
        if let Some(remaining) = self.remaining_write(Instant::now)? {
            let cap = self
                .write_slice_cap
                .map_or(PG_IO_TIMEOUT, |slice| slice.min(PG_IO_TIMEOUT));
            let capped = remaining <= cap;
            self.stream.set_write_timeout(Some(remaining.min(cap)))?;
            return Ok(capped);
        }
        if let Some(slice) = self.write_slice_cap {
            self.stream
                .set_write_timeout(Some(slice.min(PG_IO_TIMEOUT)))?;
        }
        Ok(false)
    }

    fn map_timeout(&self, result: io::Result<usize>) -> io::Result<usize> {
        match result {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if let Some((_, message)) = self.deadline {
                    Err(io::Error::new(io::ErrorKind::TimedOut, message))
                } else {
                    Err(error)
                }
            }
            other => other,
        }
    }

    fn map_write_timeout(
        &self,
        result: io::Result<usize>,
        capped_by_deadline: bool,
    ) -> io::Result<usize> {
        match result {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if let Some((_, message)) = self.deadline {
                    Err(io::Error::new(io::ErrorKind::TimedOut, message))
                } else if let Some((deadline, message)) = self.write_deadline
                    && (Instant::now() >= deadline
                        || (self.write_slice_cap.is_none() && capped_by_deadline))
                {
                    Err(io::Error::new(io::ErrorKind::TimedOut, message))
                } else {
                    Err(error)
                }
            }
            other => other,
        }
    }
}

// rustls can perform multiple socket operations in one blocking I/O call.
// Recompute the timeout at each underlying socket operation.
impl Read for PgDeadlineIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(remaining) = self.remaining(Instant::now)? {
            self.stream.set_read_timeout(Some(remaining))?;
        }
        let result = self.stream.read(buf);
        self.map_timeout(result)
    }
}

impl Write for PgDeadlineIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let capped = self.set_write_budget()?;
            let result = self.stream.write(buf);
            match self.map_write_timeout(result, capped) {
                Err(error)
                    if self.write_slice_cap.is_none()
                        && capped
                        && error.kind() == io::ErrorKind::TimedOut
                        && self.deadline.is_none()
                        && self
                            .write_deadline
                            .is_some_and(|(deadline, _)| Instant::now() < deadline) =>
                {
                    continue;
                }
                other => return other,
            }
        }
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        loop {
            let capped = self.set_write_budget()?;
            let result = self.stream.write_vectored(bufs);
            match self.map_write_timeout(result, capped) {
                Err(error)
                    if self.write_slice_cap.is_none()
                        && capped
                        && error.kind() == io::ErrorKind::TimedOut
                        && self.deadline.is_none()
                        && self
                            .write_deadline
                            .is_some_and(|(deadline, _)| Instant::now() < deadline) =>
                {
                    continue;
                }
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let capped = self.set_write_budget()?;
        match self.stream.flush() {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if let Some((_, message)) = self.deadline {
                    Err(io::Error::new(io::ErrorKind::TimedOut, message))
                } else if let Some((deadline, message)) = self.write_deadline
                    && (Instant::now() >= deadline
                        || (self.write_slice_cap.is_none() && capped))
                {
                    Err(io::Error::new(io::ErrorKind::TimedOut, message))
                } else {
                    Err(error)
                }
            }
            other => other,
        }
    }
}

pub(crate) struct PgWriteSliceGuard<'a> {
    transport: &'a mut PgTransport,
}

impl<'a> PgWriteSliceGuard<'a> {
    pub(crate) fn enter(transport: &'a mut PgTransport, slice: Duration) -> io::Result<Self> {
        transport.set_write_slice_cap(Some(slice))?;
        Ok(Self { transport })
    }

    pub(crate) fn transport(&mut self) -> &mut PgTransport {
        self.transport
    }
}

impl Drop for PgWriteSliceGuard<'_> {
    fn drop(&mut self) {
        self.transport.clear_write_slice_cap();
    }
}

pub(crate) struct PgResponseSendScope<'a> {
    transport: &'a mut PgTransport,
}

impl<'a> PgResponseSendScope<'a> {
    pub(crate) fn new(transport: &'a mut PgTransport) -> Self {
        Self { transport }
    }

    pub(crate) fn enter(transport: &'a mut PgTransport, deadline: Instant) -> io::Result<Self> {
        transport.begin_response_send(deadline)?;
        Ok(Self { transport })
    }

    pub(crate) fn transport(&mut self) -> &mut PgTransport {
        self.transport
    }
}

impl Drop for PgResponseSendScope<'_> {
    fn drop(&mut self) {
        self.transport.clear_response_send_deadline();
    }
}

impl PgTransport {
    pub(crate) fn begin_authentication(&mut self, deadline: Instant) -> io::Result<()> {
        let io = self.deadline_io()?;
        let _ = io.remaining(Instant::now)?;
        io.set_deadline(deadline, "PostgreSQL authentication deadline exceeded")
    }

    pub(crate) fn check_deadline(&mut self) -> io::Result<()> {
        self.deadline_io()?.remaining(Instant::now).map(|_| ())
    }

    pub(crate) fn finish_authentication(&mut self) -> io::Result<()> {
        self.deadline_io()?.finish()
    }

    pub(crate) fn begin_response_send(&mut self, deadline: Instant) -> io::Result<()> {
        let io = self.deadline_io()?;
        io.set_write_deadline(deadline, PG_TOTAL_SEND_DEADLINE_EXCEEDED)
    }

    pub(crate) fn check_write_deadline(&mut self) -> io::Result<()> {
        self.deadline_io()?.remaining_write(Instant::now).map(|_| ())
    }

    pub(crate) fn clear_response_send_deadline(&mut self) {
        if let Ok(io) = self.deadline_io() {
            io.clear_write_deadline();
        }
    }

    pub(crate) fn set_write_slice_cap(&mut self, slice: Option<Duration>) -> io::Result<()> {
        self.deadline_io()?.set_write_slice_cap(slice)
    }

    pub(crate) fn clear_write_slice_cap(&mut self) {
        if let Ok(io) = self.deadline_io() {
            io.clear_write_slice_cap();
        }
    }

    fn deadline_io(&mut self) -> io::Result<&mut PgDeadlineIo> {
        match self {
            Self::Plain(stream) => Ok(stream),
            Self::Tls(stream) => Ok(&mut stream.sock),
            Self::Closed => Err(io::ErrorKind::NotConnected.into()),
        }
    }

    pub(crate) fn upgrade_tls(
        &mut self,
        mut config: Arc<ServerConfig>,
        startup_deadline: Instant,
    ) -> io::Result<()> {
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
        // Hand off from the TLS handshake deadline to the accept-anchored
        // total startup deadline across the encrypted StartupMessage phase.
        stream.set_deadline(startup_deadline, "PostgreSQL startup deadline exceeded")?;
        *self = Self::Tls(Box::new(StreamOwned::new(connection, stream)));
        Ok(())
    }

    pub(crate) fn can_write_pg(&self) -> bool {
        match self {
            Self::Plain(stream) => !stream.framing_broken,
            Self::Tls(stream) => !stream.get_ref().framing_broken,
            Self::Closed => false,
        }
    }

    pub(crate) fn mark_framing_broken(&mut self) {
        if let Ok(io) = self.deadline_io() {
            io.framing_broken = true;
        }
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

    pub(crate) fn connection_alive_probe(&self) -> Option<crate::conn::ConnectionAliveProbe> {
        let stream = self.socket().ok()?.try_clone().ok()?;
        Some(Arc::new(move || {
            astersql_server_internal_util::probe_tcp_stream_alive(&stream) != 0
        }))
    }

    pub(crate) fn is_peer_alive(&self) -> bool {
        self.socket().ok().is_none_or(|stream| {
            astersql_server_internal_util::probe_tcp_stream_alive(stream) != 0
        })
    }

    pub(crate) fn read_timeout(&self) -> io::Result<Option<Duration>> {
        self.socket()?.read_timeout()
    }

    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket()?.set_read_timeout(timeout)
    }

    pub(crate) fn write_timeout(&self) -> io::Result<Option<Duration>> {
        self.socket()?.write_timeout()
    }

    pub(crate) fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket()?.set_write_timeout(timeout)
    }

    pub(crate) fn close(&mut self) {
        if let Self::Tls(stream) = self
            && !stream.get_ref().framing_broken
        {
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
        if let Ok(stream) = self.socket()
            && let Err(error) = stream.shutdown(Shutdown::Both)
            && error.kind() == io::ErrorKind::NotConnected
        {
            let _ = stream.shutdown(Shutdown::Read);
            let _ = stream.shutdown(Shutdown::Write);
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
        self.check_write_deadline()?;
        let result = self.writer()?.write(buf);
        if let Err(error) = &result
            && !matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )
        {
            self.mark_framing_broken();
        }
        result
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.check_write_deadline()?;
        let result = self.writer()?.write_vectored(bufs);
        if let Err(error) = &result
            && !matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )
        {
            self.mark_framing_broken();
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_write_deadline()?;
        let result = self.writer()?.flush();
        if let Err(error) = &result
            && !matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )
        {
            self.mark_framing_broken();
        }
        result
    }
}
