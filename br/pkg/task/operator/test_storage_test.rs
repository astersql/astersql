// Copyright 2026 AsterSQL.

use std::io::{self, Read};

use astersql_objstore::parse::InvalidURLPlaceholder;

use crate::stubs::FlagSet;
use crate::test_storage::{
    DefineFlagsForTestStorageConfig, RunTestStorage, TestStorageConfig, fill_random_from_reader,
};

struct FailingRandom;

impl Read for FailingRandom {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("entropy unavailable"))
    }
}

#[test]
fn random_generation_failure_is_propagated() {
    let err = fill_random_from_reader(&mut FailingRandom, &mut [0; 16]).unwrap_err();
    assert!(err.msg.contains("failed to generate test data"));
    assert!(err.msg.contains("entropy unavailable"));
}

#[test]
fn TestStorageConfigLogRedaction() {
    const CHILD: &str = "TASK19_STORAGE_LOG_CHILD";
    const ENDPOINT: &str = "FAKE_USER:FAKE_PASS@host:9000";
    const ENDPOINT_FLAGS: [&str; 3] = ["s3.endpoint", "gcs.endpoint", "azblob.endpoint"];
    if std::env::var_os(CHILD).is_some() {
        let mut flags = FlagSet::new();
        DefineFlagsForTestStorageConfig(&mut flags);
        flags.SetString("storage", "s3://redaction-repro/prefix");
        flags.SetInt64("test-data-size", 1024);
        for flag in ENDPOINT_FLAGS {
            flags.SetString(flag, ENDPOINT);
        }
        let mut cfg = TestStorageConfig::default();
        cfg.ParseFromFlags(&flags).unwrap();
        let original = cfg.BackendOptions.clone();
        assert_eq!(original.s3.endpoint, ENDPOINT);
        assert_eq!(original.gcs.endpoint, ENDPOINT);
        assert_eq!(original.azblob.endpoint, ENDPOINT);

        let error = RunTestStorage(cfg.clone()).unwrap_err();
        assert!(error.msg.contains("failed to parse storage backend"));
        assert!(error.msg.contains("invalid S3 endpoint URL"));
        assert_eq!(cfg.BackendOptions, original);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "test_storage_test::TestStorageConfigLogRedaction",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let logs: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("Starting external storage test"))
        .collect();
    assert_eq!(logs.len(), 1, "{stderr}");
    let log = logs[0];
    for secret in ["FAKE_USER", "FAKE_PASS"] {
        assert!(!log.contains(secret), "{log}");
    }
    for backend in [
        "S3BackendOptions",
        "GCSBackendOptions",
        "AzblobBackendOptions",
    ] {
        assert!(
            log.contains(&format!("{backend} {{ endpoint: {InvalidURLPlaceholder:?}")),
            "{log}"
        );
    }
    assert_eq!(log.matches(InvalidURLPlaceholder).count(), 3, "{log}");
    assert!(output.status.success(), "{stderr}");
}

#[test]
fn port_cb395494e6_storage_start_log_redacts_uri() {
    if let Some(case) = std::env::var_os("TASK20_STORAGE_LOG_CHILD") {
        let query = if case == "encoded" {
            "%7B%22tenant%22%3A%22%23context-value%22%7D"
        } else {
            r##"{"tenant":"#context-value"}"##
        };
        let mut cfg = TestStorageConfig {
            StorageURI: format!("s3:///?sse-kms-context={query}"),
            TestDataSize: 1024,
            CleanupOnSuccess: true,
            ..Default::default()
        };
        cfg.BackendOptions.s3.session_token = "session-token-value".into();
        cfg.BackendOptions.s3.sse_kms_context = r##"{"tenant":"#context-value"}"##.into();
        let original = cfg.BackendOptions.clone();
        RunTestStorage(cfg.clone()).unwrap();
        assert_eq!(cfg.BackendOptions, original);
        return;
    }
    for case in ["encoded", "raw"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "test_storage_test::port_cb395494e6_storage_start_log_redacts_uri",
                "--nocapture",
            ])
            .env("TASK20_STORAGE_LOG_CHILD", case)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.matches("Starting external storage test").count(), 1);
        for secret in ["context-value", "session-token-value"] {
            assert!(!stderr.contains(secret), "{stderr}");
        }
    }
}
