// Copyright 2026 AsterSQL.

use astersql_privilege_privileges::PgScramVerifier;
use aws_lc_rs::{constant_time, digest, hmac};

const KEY_LEN: usize = 32;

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
