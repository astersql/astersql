// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Tracks status connections so shutdown can interrupt incomplete HTTP/TLS reads.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, Weak};

pub(crate) trait StatusAcceptor: Send + Sync {
    fn accept(&self) -> io::Result<(TcpStream, SocketAddr)>;
    fn close(&self) -> io::Result<()>;
}

struct TcpStatusAcceptor {
    listener: Mutex<Option<TcpListener>>,
}

impl StatusAcceptor for TcpStatusAcceptor {
    fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        let listener = self.listener.lock().expect("status listener lock poisoned");
        listener
            .as_ref()
            .ok_or_else(listener_closed_error)?
            .accept()
    }

    fn close(&self) -> io::Result<()> {
        self.listener
            .lock()
            .expect("status listener lock poisoned")
            .take();
        Ok(())
    }
}

#[derive(Default)]
struct StatusState {
    closed: bool,
    next_connection_id: u64,
    connections: HashMap<u64, TcpStream>,
}

struct StatusListenerInner {
    acceptor: Arc<dyn StatusAcceptor>,
    address: SocketAddr,
    state: Mutex<StatusState>,
}

/// Listener wrapper that closes every accepted status connection with the socket.
#[derive(Clone)]
pub(crate) struct StatusListener {
    inner: Arc<StatusListenerInner>,
}

impl StatusListener {
    pub(crate) fn new(listener: TcpListener) -> io::Result<Self> {
        let address = listener.local_addr()?;
        Ok(Self::from_acceptor(
            Arc::new(TcpStatusAcceptor {
                listener: Mutex::new(Some(listener)),
            }),
            address,
        ))
    }

    fn from_acceptor(acceptor: Arc<dyn StatusAcceptor>, address: SocketAddr) -> Self {
        Self {
            inner: Arc::new(StatusListenerInner {
                acceptor,
                address,
                state: Mutex::new(StatusState::default()),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(acceptor: Arc<dyn StatusAcceptor>, address: SocketAddr) -> Self {
        Self::from_acceptor(acceptor, address)
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.inner.address
    }

    pub(crate) fn accept(&self) -> io::Result<(StatusConnection, SocketAddr)> {
        if self
            .inner
            .state
            .lock()
            .expect("status connection lock poisoned")
            .closed
        {
            return Err(listener_closed_error());
        }

        let (stream, remote_address) = self.inner.acceptor.accept()?;
        let tracked_stream = match stream.try_clone() {
            Ok(stream) => stream,
            Err(error) => {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(error);
            }
        };
        let mut state = self
            .inner
            .state
            .lock()
            .expect("status connection lock poisoned");
        if state.closed {
            drop(state);
            let _ = stream.shutdown(Shutdown::Both);
            return Err(listener_closed_error());
        }
        let connection_id = state.next_connection_id;
        state.next_connection_id = state.next_connection_id.wrapping_add(1);
        state.connections.insert(connection_id, tracked_stream);
        drop(state);

        Ok((
            StatusConnection {
                stream,
                connection_id,
                listener: Arc::downgrade(&self.inner),
            },
            remote_address,
        ))
    }

    pub(crate) fn close(&self) -> io::Result<()> {
        let connections = {
            let mut state = self
                .inner
                .state
                .lock()
                .expect("status connection lock poisoned");
            if state.closed {
                return Ok(());
            }
            state.closed = true;
            std::mem::take(&mut state.connections)
        };

        let listener_result = self.inner.acceptor.close();
        for connection in connections.into_values() {
            let _ = connection.shutdown(Shutdown::Both);
        }
        listener_result
    }

    #[cfg(test)]
    pub(crate) fn active_connection_count(&self) -> usize {
        self.inner
            .state
            .lock()
            .expect("status connection lock poisoned")
            .connections
            .len()
    }
}

fn listener_closed_error() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "status listener is closed")
}

/// Accepted status stream that unregisters itself when request processing ends.
pub(crate) struct StatusConnection {
    stream: TcpStream,
    connection_id: u64,
    listener: Weak<StatusListenerInner>,
}

impl StatusConnection {
    pub(crate) fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.stream.set_nonblocking(nonblocking)
    }
}

impl Read for StatusConnection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buffer)
    }
}

impl Write for StatusConnection {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl Drop for StatusConnection {
    fn drop(&mut self) {
        if let Some(listener) = self.listener.upgrade() {
            listener
                .state
                .lock()
                .expect("status connection lock poisoned")
                .connections
                .remove(&self.connection_id);
        }
    }
}
