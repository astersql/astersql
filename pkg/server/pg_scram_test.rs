// Copyright 2026 AsterSQL.

use crate::pg_scram::{ClientFirst, FinalError, MECHANISM, verify_proof};
use astersql_privilege_privileges::{PgScramCredentials, PgScramVerifier as ScramVerifier};
use aws_lc_rs::{digest, hmac};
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

fn initial_parser_input(first: &[u8]) -> Vec<u8> {
    [
        MECHANISM.as_bytes(),
        b"\0",
        &i32::try_from(first.len()).unwrap().to_be_bytes(),
        first,
    ]
    .concat()
}

fn credentials_fixture() -> PgScramCredentials {
    PgScramCredentials {
        login_user: "fixture".into(),
        peer_host: "localhost".into(),
        matched_user: "fixture".into(),
        matched_host: "%".into(),
        verifier: ScramVerifier {
            iterations: 4096,
            salt: vec![7; 16],
            stored_key: [0; 32],
            server_key: [1; 32],
        },
    }
}

#[test]
fn pg15_scram_frames_initial_parser_rejects_invalid_input() {
    let valid = initial_parser_input(b"n,,n=,r=client,z=optional");
    assert!(ClientFirst::parse_initial(&valid).is_some());

    let length_offset = MECHANISM.len() + 1;
    let mut wrong_length = valid.clone();
    wrong_length[length_offset..length_offset + 4].copy_from_slice(&i32::MAX.to_be_bytes());
    for (case, input) in [
        ("truncated length", valid[..length_offset + 3].to_vec()),
        ("truncated first", valid[..valid.len() - 1].to_vec()),
        ("declared length exceeds input", wrong_length),
        ("missing first", initial_parser_input(b"")),
        (
            "final instead of first",
            initial_parser_input(b"c=biws,r=client,p=AAAA"),
        ),
        (
            "duplicate attribute",
            initial_parser_input(b"n,,n=,r=client,r=other"),
        ),
        (
            "mandatory extension",
            initial_parser_input(b"n,,m=required,n=,r=client"),
        ),
        (
            "empty extension",
            initial_parser_input(b"n,,n=,r=client,z="),
        ),
    ] {
        assert!(
            ClientFirst::parse_initial(&input).is_none(),
            "{case} must not produce a client-first state"
        );
    }
}

#[test]
fn pg15_scram_frames_invalid_final_yields_no_identity() {
    let input = initial_parser_input(b"n,,n=,r=client");
    let suffix = b"synthetic suffix";
    let nonce = format!("client{}", STANDARD.encode(suffix));
    for (case, binding, extension, proof) in [
        ("duplicate attribute", "biws", ",c=biws", CLIENT_PROOF),
        ("mandatory extension", "biws", ",m=required", CLIENT_PROOF),
        ("empty extension", "biws", ",z=", CLIENT_PROOF),
        ("wrong channel binding", "eSws", "", CLIENT_PROOF),
        (
            "wrong decoded proof length",
            "biws",
            "",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==",
        ),
        (
            "invalid base64",
            "biws",
            "",
            "!AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        ),
        ("missing proof", "biws", "", ""),
    ] {
        let first = ClientFirst::parse_initial(&input).expect("synthetic client-first is valid");
        let response = if proof.is_empty() {
            format!("c={binding},r={nonce}{extension}")
        } else {
            format!("c={binding},r={nonce}{extension},p={proof}")
        };
        let pending = first.challenge(credentials_fixture(), suffix);
        let result = pending.verify_final(response.as_bytes());
        assert!(
            matches!(result, Err(FinalError::Invalid)),
            "{case} must fail validation before releasing an identity"
        );
    }
}

#[test]
fn pg15_scram_frames_valid_final_releases_matched_identity() {
    let input = initial_parser_input(b"n,,n=,r=client");
    let first = ClientFirst::parse_initial(&input).expect("synthetic client-first is valid");
    let suffix = b"synthetic suffix";
    let final_bare = format!("c=biws,r=client{}", STANDARD.encode(suffix));

    let mut credentials = credentials_fixture();
    let client_key = [42_u8; 32];
    let stored_key = digest::digest(&digest::SHA256, &client_key);
    credentials
        .verifier
        .stored_key
        .copy_from_slice(stored_key.as_ref());
    let pending = first.challenge(credentials, suffix);
    let transcript = format!("n=,r=client,{},{final_bare}", pending.server_first());
    let client_signature = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, stored_key.as_ref()),
        transcript.as_bytes(),
    );
    let proof: [u8; 32] =
        std::array::from_fn(|index| client_key[index] ^ client_signature.as_ref()[index]);
    let response = format!("{final_bare},p={}", STANDARD.encode(proof));
    let Ok((_, identity)) = pending.verify_final(response.as_bytes()) else {
        panic!("valid proof must release the matched identity");
    };
    let (user, peer_host, matched_host) = identity.into_parts();
    assert_eq!(
        (user.as_str(), peer_host.as_str(), matched_host.as_str()),
        ("fixture", "localhost", "%")
    );
}

#[test]
fn pg15_scram_proof_accepts_rfc_vector_and_signs() {
    let (verifier, proof) = proof_fixture();
    let signature = verify_proof(
        &verifier,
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
        verify_proof(
            &verifier,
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
            verify_proof(&verifier, messages[0], messages[1], messages[2], proof).is_none(),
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
