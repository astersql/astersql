// Copyright 2026 AsterSQL.

use std::io::{self, Cursor, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

struct CloseTrackingReader {
    inner: Cursor<Vec<u8>>,
    close_count: Arc<AtomicUsize>,
    close_error: bool,
}

impl Read for CloseTrackingReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buffer)
    }
}

impl crate::ReadCloser for CloseTrackingReader {
    fn close(&mut self) -> io::Result<()> {
        self.close_count.fetch_add(1, Ordering::SeqCst);
        if self.close_error {
            Err(io::Error::other("close failed"))
        } else {
            Ok(())
        }
    }
}

#[test]
fn test_open_commit_10017f5() {
    struct Case {
        name: &'static str,
        content_length: Option<i64>,
        content_range: Option<&'static str>,
        start_offset: i64,
        end_offset: i64,
        data: &'static [u8],
        error_contains: Option<&'static str>,
    }

    let cases = [
        Case {
            name: "missing content length",
            content_length: None,
            content_range: None,
            start_offset: 0,
            end_offset: 0,
            data: b"",
            error_contains: Some("The S3 object has no content length"),
        },
        Case {
            name: "missing content range",
            content_length: None,
            content_range: None,
            start_offset: 1,
            end_offset: 4,
            data: b"",
            error_contains: Some("ContentRange is empty"),
        },
        Case {
            name: "empty content range",
            content_length: None,
            content_range: Some(""),
            start_offset: 1,
            end_offset: 4,
            data: b"",
            error_contains: Some("ContentRange is empty"),
        },
        Case {
            name: "malformed content range",
            content_length: None,
            content_range: Some("invalid"),
            start_offset: 1,
            end_offset: 4,
            data: b"",
            error_contains: Some("invalid content range"),
        },
        Case {
            name: "content range overflow",
            content_length: None,
            content_range: Some("bytes 1-3/9223372036854775808"),
            start_offset: 1,
            end_offset: 4,
            data: b"",
            error_contains: Some("invalid size value"),
        },
        Case {
            name: "range start mismatch",
            content_length: None,
            content_range: Some("bytes 0-3/5"),
            start_offset: 1,
            end_offset: 4,
            data: b"",
            error_contains: Some("expected range:"),
        },
        Case {
            name: "range end mismatch",
            content_length: None,
            content_range: Some("bytes 1-2/5"),
            start_offset: 1,
            end_offset: 4,
            data: b"",
            error_contains: Some("expected range:"),
        },
        Case {
            name: "full object",
            content_length: Some(5),
            content_range: None,
            start_offset: 0,
            end_offset: 0,
            data: b"abcde",
            error_contains: None,
        },
        Case {
            name: "empty object",
            content_length: Some(0),
            content_range: None,
            start_offset: 0,
            end_offset: 0,
            data: b"",
            error_contains: None,
        },
        Case {
            name: "bounded range",
            content_length: None,
            content_range: Some("bytes 1-3/5"),
            start_offset: 1,
            end_offset: 4,
            data: b"bcd",
            error_contains: None,
        },
        Case {
            name: "open ended range",
            content_length: None,
            content_range: Some("bytes 1-4/5"),
            start_offset: 1,
            end_offset: 0,
            data: b"bcde",
            error_contains: None,
        },
    ];

    for case in cases {
        let close_count = Arc::new(AtomicUsize::new(0));
        let mut client = crate::mock::client_mock::NewMockPrefixClient();
        let body_close_count = Arc::clone(&close_count);
        let content_range = case.content_range.map(str::to_owned);
        let data = case.data.to_vec();
        let close_error = case.error_contains.is_some();
        client
            .expect_GetObject()
            .times(1)
            .return_once(move |_, _, start_offset, end_offset| {
                Ok(Some(crate::GetResp {
                    Body: Box::new(CloseTrackingReader {
                        inner: Cursor::new(data),
                        close_count: body_close_count,
                        close_error,
                    }),
                    IsFullRange: start_offset == 0 && end_offset == 0,
                    ContentLength: case.content_length,
                    ContentRange: content_range,
                }))
            });
        let storage = NewStorage(
            client,
            storeapi::NewBucketPrefix("bucket", "root"),
            backuppb::S3 {
                Bucket: "bucket".into(),
                Prefix: "root/".into(),
                ..Default::default()
            },
            None,
        );
        let option =
            (case.start_offset != 0 || case.end_offset != 0).then_some(storeapi::ReaderOption {
                StartOffset: Some(case.start_offset),
                EndOffset: (case.end_offset != 0).then_some(case.end_offset),
                ..Default::default()
            });

        let result = storage.Open(storeapi::Context::default(), "file", option.as_ref());
        if let Some(expected) = case.error_contains {
            let error = result
                .err()
                .unwrap_or_else(|| panic!("{}: expected validation error", case.name));
            assert!(
                error.to_string().contains(expected),
                "{}: {error:#}",
                case.name
            );
            assert_eq!(
                close_count.load(Ordering::SeqCst),
                1,
                "{}: validation failure must close the body exactly once",
                case.name
            );
            continue;
        }

        let mut reader = result.unwrap_or_else(|error| panic!("{}: {error:#}", case.name));
        assert_eq!(close_count.load(Ordering::SeqCst), 0, "{}", case.name);
        let mut data = Vec::new();
        reader.read_to_end(&mut data).unwrap();
        assert_eq!(data, case.data, "{}", case.name);
        reader.close().unwrap();
        assert_eq!(close_count.load(Ordering::SeqCst), 1, "{}", case.name);
    }
}

#[test]
fn test_s3_delete_objects_limit_commit_e722f8f() {
    use std::sync::{Arc, Mutex};

    let batches = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&batches);
    let mut client = crate::mock::client_mock::NewMockPrefixClient();
    client
        .expect_DeleteObjects()
        .times(3)
        .returning(move |_ctx, names| {
            recorded.lock().unwrap().push(names.to_vec());
            Ok(())
        });
    let storage = NewStorage(
        client,
        storeapi::NewBucketPrefix("bucket", "root"),
        backuppb::S3 {
            Bucket: "bucket".into(),
            Prefix: "root/".into(),
            ..Default::default()
        },
        None,
    );
    let names = (0..(2 * storeapi::S3DeleteObjectsLimit + 1))
        .map(|index| format!("object-{index}"))
        .collect::<Vec<_>>();
    storage
        .DeleteFiles(&storeapi::Context::default(), &names)
        .unwrap();
    let batches = batches.lock().unwrap();
    assert_eq!(
        batches.iter().map(Vec::len).collect::<Vec<_>>(),
        [
            storeapi::S3DeleteObjectsLimit,
            storeapi::S3DeleteObjectsLimit,
            1,
        ]
    );
    assert_eq!(batches.concat(), names);
}

#[test]
fn apply_distinguishes_missing_scheme_from_missing_host_like_go() {
    let mut target = backuppb::S3::default();

    let missing_scheme = S3BackendOptions {
        Endpoint: "example.com".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        missing_scheme.Apply(&mut target).unwrap_err().to_string(),
        "scheme not found in endpoint"
    );

    let missing_host = S3BackendOptions {
        Endpoint: "http:/bucket".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        missing_host.Apply(&mut target).unwrap_err().to_string(),
        "host not found in endpoint"
    );
}

#[test]
fn port_cb395494e6_context_flag_is_registered() {
    let mut flags = pflag::FlagSet::default();
    DefineS3Flags(&mut flags);
    flags
        .Set("s3.sse-kms-context", r#"{"key":"secret"}"#)
        .unwrap();
}

#[test]
fn port_cb395494e6_context_encoding_and_flags() {
    fn same_sentinel<T: std::error::Error + PartialEq + 'static>(
        root: &(dyn std::error::Error + 'static),
        sentinel: &T,
    ) -> bool {
        root.downcast_ref::<T>() == Some(sentinel)
    }
    use base64::Engine as _;
    for (raw, normalized) in [
        ("", ""),
        ("{}", "{}"),
        (r#"{"\ud800":"\udc00"}"#, r#"{"�":"�"}"#),
        (
            " \n { \"tenant\" : \"tenant-a\", \"purpose\":\"backup\" } \t",
            r#"{"purpose":"backup","tenant":"tenant-a"}"#,
        ),
        (
            r#"{"租户":"租户一","emoji":"😀","escaped":"\u4e2d"}"#,
            r#"{"emoji":"😀","escaped":"中","租户":"租户一"}"#,
        ),
        (
            r#"{"key":"a+b / = & \" \\ \n"}"#,
            r#"{"key":"a+b / = \u0026 \" \\ \n"}"#,
        ),
    ] {
        let mut flags = pflag::FlagSet::default();
        DefineS3Flags(&mut flags);
        flags.Set("s3.sse-kms-context", raw).unwrap();
        flags.Set("s3.sse", "aws:kms").unwrap();
        let mut options = S3BackendOptions::default();
        options.ParseFromFlags(&flags).unwrap();
        let mut backend = backuppb::S3::default();
        for _ in 0..2 {
            options.Apply(&mut backend).unwrap();
            assert_eq!(
                backend.SseKmsEncryptionContext,
                base64::engine::general_purpose::STANDARD.encode(normalized)
            );
            assert_eq!(backend.Sse, "aws:kms");
            assert!(backend.SseKmsKeyId.is_empty());
        }
    }
    for raw in [
        " \n\t",
        "null",
        "[]",
        r#""secret-value""#,
        r#"{"secret-value":1}"#,
        r#"{"secret-value":null}"#,
        r#"{"secret-value":true}"#,
        r#"{"secret-value":{}}"#,
        r#"{"secret-value":[]}"#,
        r#"{"key":"secret-value","key":"other"}"#,
        r#"{"key":"secret-value","\u006bey":"other"}"#,
        r#"{"key":"secret-value""#,
        r#"{"key":"secret-value"}{}"#,
        r#"{"key":"secret-value"}garbage"#,
    ] {
        let error = encode_sse_kms_context(raw.as_bytes()).unwrap_err();
        assert!(same_sentinel(
            error.root_cause(),
            &*berrors::ErrStorageInvalidConfig
        ));
        assert!(
            error
                .root_cause()
                .to_string()
                .contains("BR:ExternalStorage:ErrStorageInvalidConfig")
        );
        let error = error.to_string();
        assert!(error.contains("sse-kms-context"));
        assert!(!error.contains("secret-value"));
    }
    assert!(encode_sse_kms_context(b"{\"key\":\"secret-value\xff\"}").is_err());
}

#[test]
fn port_cb395494e6_aws_context_requires_explicit_kms() {
    for (sse, key, provider, invalid) in [
        ("", "", "", true),
        ("", "test-key", "aws", true),
        ("AES256", "", "", true),
        ("AES256", "test-key", "aws", true),
        ("", "test-key", "ceph", false),
        ("AES256", "", "ceph", false),
        ("aws:kms", "", "aws", false),
        ("aws:kms", "test-key", "", false),
        ("aws:kms:dsse", "test-key", "aws", false),
    ] {
        let options = S3BackendOptions {
            Sse: sse.into(),
            SseKmsKeyID: key.into(),
            Provider: provider.into(),
            SseKmsContext: r#"{"tenant":"tenant-a"}"#.into(),
            ..Default::default()
        };
        let mut backend = backuppb::S3::default();
        let result = options.Apply(&mut backend);
        assert_eq!(result.is_err(), invalid);
        if let Err(error) = result {
            assert!(!error.to_string().contains("tenant-a"));
        } else {
            assert_eq!(
                (
                    backend.Sse.as_str(),
                    backend.SseKmsKeyId.as_str(),
                    backend.Provider.as_str()
                ),
                (sse, key, provider)
            );
        }
    }
}

#[test]
fn test_apply_commit_3c21da0() {
    use crate::{S3BackendOptions, backuppb};
    for endpoint in [
        "https://FAKE_USER:FAKE_PASS@host/path%zz?sig=FAKE_SIGNATURE",
        "https://FAKE_USER:FAKE_PASS@host:badport/path?sig=FAKE_SIGNATURE",
        "https://FAKE_USER:FAKE_PASS@host/path\n?sig=FAKE_SIGNATURE",
    ] {
        let options = S3BackendOptions {
            Endpoint: endpoint.into(),
            ..Default::default()
        };
        let mut backend = backuppb::S3::default();
        let error = options.Apply(&mut backend).unwrap_err();
        assert_eq!(error.to_string(), "invalid S3 endpoint URL");
        assert!(format!("{error:#}").contains("BR:ExternalStorage:ErrStorageInvalidConfig"));
        assert!(!format!("{error:?}").contains("FAKE_"));
        assert_eq!(backend, backuppb::S3::default());
    }
}

#[test]
fn test_interface_commit_51945ff() {
    assert_eq!(s3like::TOSProvider, "tos-sdk");
    assert_eq!(s3like::BackendTOS, "tos");
    for (suffix, want) in [
        ("", false),
        ("&force-path-style=true", true),
        ("&force_path_style=true", true),
    ] {
        let mut opts = s3like::S3BackendOptions {
            Provider: "volcengine".into(),
            ForcePathStyle: true,
            ..Default::default()
        };
        opts.SetForcePathStyle(&format!("s3://bucket?provider=volcengine{suffix}"));
        assert_eq!(opts.ForcePathStyle, want);
    }
}
