// Copyright 2026 AsterSQL.

use astersql_privilege_privileges::{PgScramCredentials, PgScramVerifier};
use aws_lc_rs::{constant_time, digest, hmac};
use base64::{Engine as _, engine::general_purpose::STANDARD};

const KEY_LEN: usize = 32;
pub(crate) const MECHANISM: &str = "SCRAM-SHA-256";

/// Account identity released by a successful proof, with no credential material.
pub(crate) struct VerifiedScramIdentity {
    matched_user: String,
    peer_host: String,
    matched_host: String,
}

impl VerifiedScramIdentity {
    pub(crate) fn into_parts(self) -> (String, String, String) {
        (self.matched_user, self.peer_host, self.matched_host)
    }
}

pub(crate) struct ClientFirst<'a> {
    header: &'a str,
    bare: &'a str,
    nonce: &'a str,
}

impl<'a> ClientFirst<'a> {
    pub(crate) fn parse_initial(body: &'a [u8]) -> Option<Self> {
        let initial = body
            .strip_prefix(MECHANISM.as_bytes())?
            .strip_prefix(b"\0")?;
        let (length, first) = initial.split_at_checked(4)?;
        if usize::try_from(i32::from_be_bytes(length.try_into().ok()?)).ok()? != first.len() {
            return None;
        }
        let first = std::str::from_utf8(first).ok()?;
        // No authorization-identity override or channel binding is available.
        // 'y' is valid when the client supports binding and the server advertises no PLUS.
        let bare = first
            .strip_prefix("n,,")
            .or_else(|| first.strip_prefix("y,,"))?;
        let fields = attributes(bare)?;
        let [('n', username), ('r', nonce), ..] = fields.as_slice() else {
            return None;
        };
        if !valid_username(username) || !valid_nonce(nonce) {
            return None;
        }
        Some(Self {
            header: &first[..3],
            bare,
            nonce,
        })
    }

    pub(crate) fn challenge(
        self,
        credentials: PgScramCredentials,
        suffix: &[u8],
    ) -> PendingScram<'a> {
        let nonce = format!("{}{}", self.nonce, STANDARD.encode(suffix));
        let server_first = format!(
            "r={nonce},s={},i={}",
            STANDARD.encode(&credentials.verifier.salt),
            credentials.verifier.iterations
        );
        PendingScram {
            first: self,
            nonce,
            server_first,
            credentials,
        }
    }
}

/// A challenge accepts exactly one final response, including on failure.
pub(crate) struct PendingScram<'a> {
    first: ClientFirst<'a>,
    nonce: String,
    server_first: String,
    credentials: PgScramCredentials,
}

impl PendingScram<'_> {
    pub(crate) fn server_first(&self) -> &str {
        &self.server_first
    }

    pub(crate) fn verify_final(
        self,
        response: &[u8],
    ) -> Result<(String, VerifiedScramIdentity), FinalError> {
        let response = std::str::from_utf8(response).map_err(|_| FinalError::Invalid)?;
        let fields = attributes(response).ok_or(FinalError::Invalid)?;
        let [('c', binding), ('r', returned_nonce), .., ('p', proof)] = fields.as_slice() else {
            return Err(FinalError::Invalid);
        };
        if *binding != STANDARD.encode(self.first.header) || *returned_nonce != self.nonce.as_str()
        {
            return Err(FinalError::Invalid);
        }
        let (without_proof, _) = response.rsplit_once(",p=").ok_or(FinalError::Invalid)?;
        let mut decoded = [0; KEY_LEN];
        if proof.len() != KEY_LEN.div_ceil(3) * 4
            || STANDARD.decode_slice(proof, &mut decoded).ok() != Some(KEY_LEN)
        {
            return Err(FinalError::Invalid);
        }
        let signature = verify_proof(
            &self.credentials.verifier,
            self.first.bare.as_bytes(),
            self.server_first.as_bytes(),
            without_proof.as_bytes(),
            decoded,
        )
        .ok_or(FinalError::InvalidPassword)?;
        Ok((
            format!("v={}", STANDARD.encode(signature)),
            VerifiedScramIdentity {
                matched_user: self.credentials.matched_user,
                peer_host: self.credentials.peer_host,
                matched_host: self.credentials.matched_host,
            },
        ))
    }
}

pub(crate) enum FinalError {
    Invalid,
    InvalidPassword,
}

fn attributes(message: &str) -> Option<Vec<(char, &str)>> {
    let mut seen = [false; 128];
    let mut fields = Vec::new();
    for field in message.split(',') {
        let (name, value) = field.split_once('=')?;
        let [key] = *name.as_bytes() else {
            return None;
        };
        // RFC 5802 reserves 'm' for mandatory extensions.
        if !key.is_ascii_alphabetic() || key == b'm' || seen[key as usize] || value.contains('\0') {
            return None;
        }
        // PostgreSQL clients may omit the username value in client-first.
        if value.is_empty() && !(key == b'n' && fields.is_empty()) {
            return None;
        }
        seen[key as usize] = true;
        fields.push((char::from(key), value));
    }
    Some(fields)
}

fn valid_nonce(nonce: &str) -> bool {
    !nonce.is_empty()
        && nonce
            .bytes()
            .all(|byte| (b'!'..=b'~').contains(&byte) && byte != b',')
}

fn valid_username(mut name: &str) -> bool {
    // PostgreSQL takes the identity from StartupMessage and clients may send n=.
    while let Some((_, escape)) = name.split_once('=') {
        let Some(rest) = escape
            .strip_prefix("2C")
            .or_else(|| escape.strip_prefix("3D"))
        else {
            return false;
        };
        name = rest;
    }
    true
}

/// Verifies the decoded proof against the original SCRAM message bytes.
/// The caller validates the message framing, channel binding and nonce.
pub(crate) fn verify_proof(
    verifier: &PgScramVerifier,
    client_first_bare: &[u8],
    server_first: &[u8],
    client_final_without_proof: &[u8],
    proof: [u8; KEY_LEN],
) -> Option<[u8; KEY_LEN]> {
    let sign_transcript = |key: &[u8; KEY_LEN]| {
        let key = hmac::Key::new(hmac::HMAC_SHA256, key);
        let mut context = hmac::Context::with_key(&key);
        context.update(client_first_bare);
        context.update(b",");
        context.update(server_first);
        context.update(b",");
        context.update(client_final_without_proof);
        context.sign()
    };

    let client_signature = sign_transcript(&verifier.stored_key);
    let mut client_key = proof;
    for (byte, signature_byte) in client_key.iter_mut().zip(client_signature.as_ref()) {
        *byte ^= signature_byte;
    }
    let candidate_stored_key = digest::digest(&digest::SHA256, &client_key);
    constant_time::verify_slices_are_equal(candidate_stored_key.as_ref(), &verifier.stored_key)
        .ok()?;

    let mut server_signature = [0; KEY_LEN];
    server_signature.copy_from_slice(sign_transcript(&verifier.server_key).as_ref());
    Some(server_signature)
}
