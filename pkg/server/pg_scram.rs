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
pub(crate) struct ScramVerifier {
    pub(crate) iterations: i32,
    pub(crate) salt: Vec<u8>,
    pub(crate) stored_key: [u8; KEY_LEN],
    pub(crate) server_key: [u8; KEY_LEN],
}

impl ScramVerifier {
    /// The credential source must confirm the permitted iteration range before production use.
    pub(crate) fn parse(input: Option<&str>) -> Option<Self> {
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
