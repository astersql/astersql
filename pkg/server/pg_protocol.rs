// Copyright 2026 AsterSQL.

//! PostgreSQL 3.0/3.2 startup framing. This module does not authenticate, open a
//! session, or share MySQL packet framing. SSL and cancellation requests belong
//! to the later negotiation layer and are not startup messages.
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read};

pub const PROTOCOL_VERSION_30: u32 = 3 << 16;
pub const PROTOCOL_VERSION_31: u32 = (3 << 16) | 1;
pub const PROTOCOL_VERSION: u32 = (3 << 16) | 2;
pub const PROTOCOL_MAJOR_3: u32 = 3;
/// Includes the length word; checked before allocating the network payload.
pub const MAX_STARTUP_LENGTH: usize = 10_000;
pub const MIN_STARTUP_LENGTH: usize = 9;

#[derive(Clone, PartialEq, Eq)]
pub struct StartupMessage {
    pub protocol_version: u32,
    /// Structural parsing preserves unknown parameters for the negotiation layer.
    /// The authentication layer must require a user and validate session options.
    pub parameters: BTreeMap<String, String>,
}

impl fmt::Debug for StartupMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartupMessage")
            .field("protocol_version", &self.protocol_version)
            .field("parameter_count", &self.parameters.len())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupError {
    InvalidLength(u32),
    LengthMismatch,
    UnsupportedVersion(u32),
    InvalidParameters,
    InvalidUtf8,
    DuplicateParameter,
    Io(io::ErrorKind),
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength(n) => write!(f, "invalid PostgreSQL startup length {n}"),
            Self::LengthMismatch => f.write_str("PostgreSQL startup length does not match payload"),
            Self::UnsupportedVersion(v) => write!(
                f,
                "unsupported PostgreSQL protocol {}.{}; only 3.0 and 3.2 are supported",
                v >> 16,
                v & 0xffff
            ),
            Self::InvalidParameters => f.write_str("invalid PostgreSQL startup parameter framing"),
            Self::InvalidUtf8 => f.write_str("PostgreSQL startup parameters must be UTF-8"),
            Self::DuplicateParameter => f.write_str("duplicate PostgreSQL startup parameter"),
            Self::Io(kind) => write!(f, "reading PostgreSQL startup failed: {kind}"),
        }
    }
}
impl std::error::Error for StartupError {}

fn checked_length(length: u32) -> Result<usize, StartupError> {
    let Ok(length_usize) = usize::try_from(length) else {
        return Err(StartupError::InvalidLength(length));
    };
    if !(MIN_STARTUP_LENGTH..=MAX_STARTUP_LENGTH).contains(&length_usize) {
        return Err(StartupError::InvalidLength(length));
    }
    Ok(length_usize)
}

/// Parse exactly one complete startup packet, including its length word.
/// No allocations are made until the packet length and version are validated.
pub fn parse_startup(packet: &[u8]) -> Result<StartupMessage, StartupError> {
    let message = parse_startup_message(packet)?;
    if !matches!(
        message.protocol_version,
        PROTOCOL_VERSION_30 | PROTOCOL_VERSION
    ) {
        return Err(StartupError::UnsupportedVersion(message.protocol_version));
    }
    Ok(message)
}

/// Structurally parse one PostgreSQL major-version-3 startup packet, keeping
/// minor version and `_pq_.*` protocol options for the negotiation layer while
/// rejecting exact duplicates and case-insensitive parameter aliases.
pub fn parse_startup_message(packet: &[u8]) -> Result<StartupMessage, StartupError> {
    let header = packet.get(..4).ok_or(StartupError::LengthMismatch)?;
    let length = checked_length(u32::from_be_bytes(header.try_into().unwrap()))?;
    if packet.len() != length {
        return Err(StartupError::LengthMismatch);
    }
    let version = u32::from_be_bytes(packet[4..8].try_into().unwrap());
    if (version >> 16) != PROTOCOL_MAJOR_3 {
        return Err(StartupError::UnsupportedVersion(version));
    }
    let mut remaining = &packet[8..];
    let mut parameters = BTreeMap::new();
    let mut canonical_names = std::collections::HashSet::new();
    loop {
        let name = take_string(&mut remaining)?;
        if name.is_empty() {
            if !remaining.is_empty() {
                return Err(StartupError::InvalidParameters);
            }
            return Ok(StartupMessage {
                protocol_version: version,
                parameters,
            });
        }
        let value = take_string(&mut remaining)?;
        let canonical = name.to_ascii_lowercase();
        if !canonical_names.insert(canonical)
            || parameters
                .insert(name.to_owned(), value.to_owned())
                .is_some()
        {
            return Err(StartupError::DuplicateParameter);
        }
    }
}

fn take_string<'a>(remaining: &mut &'a [u8]) -> Result<&'a str, StartupError> {
    let end = remaining
        .iter()
        .position(|b| *b == 0)
        .ok_or(StartupError::InvalidParameters)?;
    let value = std::str::from_utf8(&remaining[..end]).map_err(|_| StartupError::InvalidUtf8)?;
    *remaining = &remaining[end + 1..];
    Ok(value)
}

/// Read one bounded packet without consuming the next packet. The caller owns
/// read deadlines and must close the connection on framing or version errors.
pub fn read_startup(reader: &mut impl Read) -> Result<StartupMessage, StartupError> {
    read_startup_with_buffer(reader, |size| vec![0; size])
}

/// Read one bounded startup packet, invoking `allocate_packet` only after the
/// 4-byte length prefix is validated against `MIN_STARTUP_LENGTH..=MAX_STARTUP_LENGTH`.
pub fn read_startup_with_buffer(
    reader: &mut impl Read,
    allocate_packet: impl FnOnce(usize) -> Vec<u8>,
) -> Result<StartupMessage, StartupError> {
    let mut header = [0; 4];
    reader
        .read_exact(&mut header)
        .map_err(|e| StartupError::Io(e.kind()))?;
    let length = checked_length(u32::from_be_bytes(header))?;
    let mut packet = allocate_packet(length);
    debug_assert_eq!(packet.len(), length);
    packet[..4].copy_from_slice(&header);
    reader
        .read_exact(&mut packet[4..])
        .map_err(|e| StartupError::Io(e.kind()))?;
    parse_startup(&packet)
}
