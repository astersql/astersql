// Copyright 2026 AsterSQL.

use base64::{Engine as _, engine::general_purpose::STANDARD};

const PREFIX: &str = "SCRAM-SHA-256$";
const KEY_LEN: usize = 32;
const MAX_ITERATION_DIGITS: usize = 10;
// Bound parser memory for imported credentials; PostgreSQL normally generates 16-byte salts.
const MAX_SALT_LEN: usize = 1024;
const MAX_ENCODED_SALT_LEN: usize = MAX_SALT_LEN.div_ceil(3) * 4;
const ENCODED_KEY_LEN: usize = KEY_LEN.div_ceil(3) * 4;
const MAX_VERIFIER_LEN: usize =
    PREFIX.len() + MAX_ITERATION_DIGITS + MAX_ENCODED_SALT_LEN + 2 * ENCODED_KEY_LEN + 3;

/// Parsed credential material. A successful parse establishes format validity only.
pub struct PgScramVerifier {
    pub iterations: i32,
    pub salt: Vec<u8>,
    pub stored_key: [u8; KEY_LEN],
    pub server_key: [u8; KEY_LEN],
}

/// Account plugin for credentials imported through the existing user writer.
pub const PG_SCRAM_AUTH_PLUGIN: &str = "postgresql_scram_sha256";

/// Omit credential-bearing SQL from diagnostic snapshots.
pub fn pg_scram_sql_for_observation(sql: &str) -> &str {
    if [PG_SCRAM_AUTH_PLUGIN, PREFIX].into_iter().any(|marker| {
        sql.as_bytes()
            .windows(marker.len())
            .any(|window| window.eq_ignore_ascii_case(marker.as_bytes()))
    }) {
        "[SCRAM credential statement redacted]"
    } else {
        sql
    }
}

/// Login request and matched shared account, paired with its verifier.
/// This type intentionally has no Debug implementation.
pub struct PgScramCredentials {
    pub login_user: String,
    pub peer_host: String,
    pub matched_user: String,
    pub matched_host: String,
    pub verifier: PgScramVerifier,
}

impl PgScramVerifier {
    /// Bound work required by clients and require the RFC 7677 recommendation
    /// for newly imported credentials.
    pub fn parse_for_account(input: &str) -> Option<Self> {
        let verifier = Self::parse(Some(input))?;
        (4096..=1_000_000)
            .contains(&verifier.iterations)
            .then_some(verifier)
    }

    /// Parse the PostgreSQL verifier format without applying account import policy.
    pub fn parse(input: Option<&str>) -> Option<Self> {
        let input = input?;
        if input.len() > MAX_VERIFIER_LEN {
            return None;
        }
        let fields = input.strip_prefix(PREFIX)?;
        let (iteration_text, fields) = fields.split_once(':')?;
        let (encoded_salt, keys) = fields.split_once('$')?;
        let (encoded_stored_key, encoded_server_key) = keys.split_once(':')?;

        if iteration_text.len() > MAX_ITERATION_DIGITS
            || !iteration_text.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let iterations = iteration_text.parse::<i32>().ok()?;
        if iterations == 0 {
            return None;
        }

        let stored_key = decode_key(encoded_stored_key)?;
        let server_key = decode_key(encoded_server_key)?;
        let mut salt = [0; MAX_SALT_LEN];
        let salt_len = STANDARD.decode_slice(encoded_salt, &mut salt).ok()?;
        if salt_len == 0 {
            return None;
        }
        Some(Self {
            iterations,
            salt: salt[..salt_len].to_vec(),
            stored_key,
            server_key,
        })
    }
}

fn decode_key(encoded: &str) -> Option<[u8; KEY_LEN]> {
    if encoded.len() != ENCODED_KEY_LEN {
        return None;
    }
    let mut key = [0; KEY_LEN];
    (STANDARD.decode_slice(encoded, &mut key).ok()? == KEY_LEN).then_some(key)
}
