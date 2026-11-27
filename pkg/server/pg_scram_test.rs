// Copyright 2026 AsterSQL.

use crate::pg_scram::ScramVerifier;
use base64::{Engine as _, engine::general_purpose::STANDARD};

// Fixed fixture derived independently from the public RFC 7677 section 3 example.
const SALT: &str = "W22ZaJ0SNY7soEsUEjb6gQ==";
const STORED_KEY: &str = "WG5d8oPm3OtcPnkdi4Uo7BkeZkBFzpcXkuLmtbsT4qY=";
const SERVER_KEY: &str = "wfPLwcE6nTWhTAmQ7tl2KeoiWGPlZqQxSrmfPwDl2dU=";

// The raw message bytes, proof and signature come from RFC 7677 section 3.
const CLIENT_FIRST_BARE: &[u8] = b"n=user,r=rOprNGfwEbeRWgbNEkqO";
const SERVER_FIRST: &[u8] =
    b"r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
const CLIENT_FINAL_WITHOUT_PROOF: &[u8] =
    b"c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
const CLIENT_PROOF: &str = "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
const SERVER_SIGNATURE: &str = "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=";

fn verifier(iterations: &str, salt: &str, stored_key: &str, server_key: &str) -> String {
    format!("SCRAM-SHA-256${iterations}:{salt}${stored_key}:{server_key}")
}

fn proof_fixture() -> (ScramVerifier, [u8; 32]) {
    let input = verifier("4096", SALT, STORED_KEY, SERVER_KEY);
    let verifier = ScramVerifier::parse(Some(&input)).expect("valid RFC 7677 verifier fixture");
    let proof = STANDARD
        .decode(CLIENT_PROOF)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .expect("valid RFC 7677 proof fixture");
    (verifier, proof)
}

#[test]
fn pg15_scram_proof_accepts_rfc_vector_and_signs() {
    let (verifier, proof) = proof_fixture();
    let signature = verifier
        .verify_proof(
            CLIENT_FIRST_BARE,
            SERVER_FIRST,
            CLIENT_FINAL_WITHOUT_PROOF,
            proof,
        )
        .expect("valid proof must produce a server signature");
    assert!(
        STANDARD.encode(signature) == SERVER_SIGNATURE,
        "server signature must match the RFC 7677 fixture"
    );
}

#[test]
fn pg15_scram_proof_rejects_wrong_proof() {
    let (verifier, mut proof) = proof_fixture();
    proof[0] ^= 1;
    assert!(
        verifier
            .verify_proof(
                CLIENT_FIRST_BARE,
                SERVER_FIRST,
                CLIENT_FINAL_WITHOUT_PROOF,
                proof
            )
            .is_none(),
        "wrong proof must not produce a server signature"
    );
}

#[test]
fn pg15_scram_proof_rejects_each_changed_auth_message_component() {
    let (verifier, proof) = proof_fixture();
    let transcript = [CLIENT_FIRST_BARE, SERVER_FIRST, CLIENT_FINAL_WITHOUT_PROOF];
    for (index, component) in [
        "client-first-bare",
        "server-first",
        "client-final-without-proof",
    ]
    .into_iter()
    .enumerate()
    {
        // Add a valid optional attribute to change this component's raw bytes.
        let changed = [transcript[index], b",z=changed"].concat();
        let mut messages = transcript;
        messages[index] = &changed;
        assert!(
            verifier
                .verify_proof(messages[0], messages[1], messages[2], proof)
                .is_none(),
            "changing {component} must invalidate the proof"
        );
    }
}

#[test]
fn pg15_scram_verifier_preserves_fields() {
    let input = verifier("4096", SALT, STORED_KEY, SERVER_KEY);
    let parsed = ScramVerifier::parse(Some(&input)).expect("valid RFC 7677 fixture");
    assert_eq!(parsed.iterations, 4096);
    assert!(
        parsed.salt
            == [
                91, 109, 153, 104, 157, 18, 53, 142, 236, 160, 75, 20, 18, 54, 250, 129
            ],
        "salt must match"
    );
    assert!(
        parsed.stored_key
            == [
                88, 110, 93, 242, 131, 230, 220, 235, 92, 62, 121, 29, 139, 133, 40, 236, 25, 30,
                102, 64, 69, 206, 151, 23, 146, 226, 230, 181, 187, 19, 226, 166
            ],
        "StoredKey must match"
    );
    assert!(
        parsed.server_key
            == [
                193, 243, 203, 193, 193, 58, 157, 53, 161, 76, 9, 144, 238, 217, 118, 41, 234, 34,
                88, 99, 229, 102, 164, 49, 74, 185, 159, 63, 0, 229, 217, 213
            ],
        "ServerKey must match"
    );
}

#[test]
fn pg15_scram_verifier_rejects_absent_and_non_scram_credentials() {
    assert!(ScramVerifier::parse(None).is_none(), "NULL");
    for (case, input) in [
        ("missing", ""),
        ("native", "*0000000000000000000000000000000000000000"),
        ("PostgreSQL MD5", "md500000000000000000000000000000000"),
        ("wrong mechanism", "SCRAM-SHA-1$4096:c2FsdA==$YQ==:Yg=="),
    ] {
        assert!(ScramVerifier::parse(Some(input)).is_none(), "{case}");
    }
}

#[test]
fn pg15_scram_verifier_rejects_missing_and_extra_fields() {
    let valid = verifier("4096", SALT, STORED_KEY, SERVER_KEY);
    for (case, input) in [
        ("missing keys section", format!("SCRAM-SHA-256$4096:{SALT}")),
        (
            "missing key separator",
            format!("SCRAM-SHA-256$4096:{SALT}${STORED_KEY}"),
        ),
        ("empty salt", verifier("4096", "", STORED_KEY, SERVER_KEY)),
        ("empty StoredKey", verifier("4096", SALT, "", SERVER_KEY)),
        ("empty ServerKey", verifier("4096", SALT, STORED_KEY, "")),
        ("extra section", format!("{valid}$")),
        ("extra key field", format!("{valid}:")),
        (
            "extra salt field",
            verifier("4096", &format!("{SALT}:"), STORED_KEY, SERVER_KEY),
        ),
        ("trailing NUL", format!("{valid}\0")),
    ] {
        assert!(ScramVerifier::parse(Some(&input)).is_none(), "{case}");
    }
}

#[test]
fn pg15_scram_verifier_rejects_invalid_base64() {
    for (case, input) in [
        (
            "invalid salt alphabet",
            verifier("4096", "!!!!", STORED_KEY, SERVER_KEY),
        ),
        (
            "absent salt padding",
            verifier("4096", SALT.trim_end_matches('='), STORED_KEY, SERVER_KEY),
        ),
        (
            "nonzero padding bits",
            verifier("4096", "YR==", STORED_KEY, SERVER_KEY),
        ),
        (
            "invalid StoredKey alphabet",
            verifier("4096", SALT, &format!("!{}", &STORED_KEY[1..]), SERVER_KEY),
        ),
        (
            "invalid ServerKey alphabet",
            verifier("4096", SALT, STORED_KEY, &format!("_{}", &SERVER_KEY[1..])),
        ),
        (
            "embedded whitespace",
            verifier("4096", "Y Q==", STORED_KEY, SERVER_KEY),
        ),
    ] {
        assert!(ScramVerifier::parse(Some(&input)).is_none(), "{case}");
    }
}

#[test]
fn pg15_scram_verifier_rejects_wrong_key_lengths() {
    for len in [31, 33] {
        let wrong_length = STANDARD.encode(vec![0; len]);
        let input = verifier("4096", SALT, &wrong_length, SERVER_KEY);
        assert!(
            ScramVerifier::parse(Some(&input)).is_none(),
            "StoredKey length {len}"
        );
        let input = verifier("4096", SALT, STORED_KEY, &wrong_length);
        assert!(
            ScramVerifier::parse(Some(&input)).is_none(),
            "ServerKey length {len}"
        );
    }
}

#[test]
fn pg15_scram_verifier_validates_iteration_count() {
    for count in [
        "",
        "0",
        "-1",
        "+1",
        " 1",
        "1 ",
        "1.0",
        "١",
        "2147483648",
        "18446744073709551616",
    ] {
        let input = verifier(count, SALT, STORED_KEY, SERVER_KEY);
        assert!(
            ScramVerifier::parse(Some(&input)).is_none(),
            "invalid iteration count"
        );
    }
    for (encoded, expected) in [("1", 1), ("2147483647", i32::MAX)] {
        let input = verifier(encoded, SALT, STORED_KEY, SERVER_KEY);
        let parsed = ScramVerifier::parse(Some(&input)).expect("valid iteration boundary");
        assert_eq!(parsed.iterations, expected);
    }
}

#[test]
fn pg15_scram_verifier_bounds_salt_allocation() {
    let largest = STANDARD.encode([0; 1024]);
    let input = verifier("4096", &largest, STORED_KEY, SERVER_KEY);
    assert_eq!(
        ScramVerifier::parse(Some(&input))
            .expect("salt at limit")
            .salt
            .len(),
        1024
    );
    for len in [1025, 1026, 8192] {
        let oversized = STANDARD.encode(vec![0; len]);
        let input = verifier("4096", &oversized, STORED_KEY, SERVER_KEY);
        assert!(
            ScramVerifier::parse(Some(&input)).is_none(),
            "salt length {len}"
        );
    }
}
