// Copyright 2026 PingCAP, Inc.
// Copyright 2026 AsterSQL.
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

use std::io::{self, Cursor, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use s3store::*;

#[path = "main_test.rs"]
mod support;
use support::MockS3;

fn new_ks3(mock: Arc<MockS3>, bucket: &str, prefix: &str) -> KS3Storage {
    NewKS3StorageForTest(
        mock,
        &backuppb::S3 {
            Bucket: bucket.to_owned(),
            Prefix: prefix.to_owned(),
            ..Default::default()
        },
        None,
    )
}

#[test]
fn uri_uses_ks3_scheme() {
    let storage = new_ks3(Arc::new(MockS3::default()), "bucket", "prefix/");

    assert_eq!(storeapi::Storage::URI(&storage), "ks3://bucket/prefix/");
}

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

impl s3like::ReadCloser for CloseTrackingReader {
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
fn TestOpenResponseBodyOwnership() {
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
        let mock = Arc::new(MockS3::default());
        mock.push_get(Ok(GetObjectOutput {
            body: Box::new(CloseTrackingReader {
                inner: Cursor::new(case.data.to_vec()),
                close_count: Arc::clone(&close_count),
                close_error: case.error_contains.is_some(),
            }),
            content_length: case.content_length,
            content_range: case.content_range.map(str::to_owned),
        }));
        let storage = new_ks3(mock.clone(), "bucket", "prefix/");
        let option =
            (case.start_offset != 0 || case.end_offset != 0).then_some(storeapi::ReaderOption {
                StartOffset: Some(case.start_offset),
                EndOffset: (case.end_offset != 0).then_some(case.end_offset),
                ..Default::default()
            });

        let result = storeapi::Storage::Open(
            &storage,
            &storeapi::Context::default(),
            "file",
            option.as_ref(),
        );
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
        mock.assert_drained();
    }
}

#[test]
fn test_delete_files_commit_e722f8f() {
    let mock = Arc::new(MockS3::default());
    let storage = new_ks3(mock.clone(), "bucket", "prefix/");
    let names = (0..(2 * storeapi::S3DeleteObjectsLimit + 1))
        .map(|index| format!("object-{index}"))
        .collect::<Vec<_>>();

    storeapi::Storage::DeleteFiles(&storage, &storeapi::Context::default(), &names).unwrap();

    let calls = mock.calls.lock().unwrap();
    assert_eq!(
        calls
            .delete_batches
            .iter()
            .map(|(input, _)| input.keys.len())
            .collect::<Vec<_>>(),
        [
            storeapi::S3DeleteObjectsLimit,
            storeapi::S3DeleteObjectsLimit,
            1,
        ]
    );
    assert_eq!(calls.delete_batches[0].0.keys[0], "prefix/object-0");
    assert_eq!(
        calls.delete_batches[2].0.keys[0],
        format!("prefix/object-{}", 2 * storeapi::S3DeleteObjectsLimit)
    );
}

#[test]
fn copy_from_deletes_existing_target_and_retries() {
    let mock = Arc::new(MockS3::default());
    mock.push_copy(Err(api_error("ObjectAlreayExists", "target exists")));
    mock.push_delete(Ok(()));
    mock.push_copy(Ok(()));
    let source = new_ks3(mock.clone(), "source-bucket", "source-prefix/");
    let destination = new_ks3(mock.clone(), "destination-bucket", "destination-prefix/");
    let ctx = storeapi::Context::default();

    destination
        .CopyFrom(
            &ctx,
            &source,
            &storeapi::CopySpec {
                From: "from-object".to_owned(),
                To: "to-object".to_owned(),
            },
        )
        .unwrap();

    let calls = mock.calls.lock().unwrap();
    assert_eq!(calls.copies.len(), 2);
    assert_eq!(calls.deletes.len(), 1);
    assert_eq!(calls.deletes[0].0.bucket, "destination-bucket");
    assert_eq!(calls.deletes[0].0.key, "destination-prefix/to-object");
    drop(calls);
    mock.assert_drained();
}

#[derive(Default)]
struct ListV1Probe {
    called: AtomicBool,
}

impl S3API for ListV1Probe {
    fn list_objects(
        &self,
        _: &storeapi::Context,
        input: &ListObjectsInput,
        _: RequestOptions,
    ) -> anyhow::Result<ListObjectsOutput> {
        assert_eq!(input.bucket, "bucket");
        assert_eq!(input.prefix, "prefix/");
        assert_eq!(input.max_keys, 1);
        self.called.store(true, Ordering::SeqCst);
        Ok(ListObjectsOutput::default())
    }
}

#[test]
fn permission_helpers_match_ks3_sdk_error_and_list_v1_semantics() {
    let ctx = storeapi::Context::default();
    let options = backuppb::S3 {
        Bucket: "bucket".to_owned(),
        Prefix: "prefix/".to_owned(),
        ..Default::default()
    };
    let list_probe = ListV1Probe::default();
    listObjectsCheckKS3(&ctx, &list_probe, &options).unwrap();
    assert!(list_probe.called.load(Ordering::SeqCst));

    let get_mock = MockS3::default();
    get_mock.push_get(Err(anyhow::anyhow!("plain transport error")));
    getObjectCheckKS3(&ctx, &get_mock, &options).unwrap();
    get_mock.push_get(Err(api_error("AccessDenied", "denied")));
    assert!(getObjectCheckKS3(&ctx, &get_mock, &options).is_err());

    let put_mock = MockS3::default();
    put_mock.push_put(Ok(()));
    put_mock.push_delete(Err(api_error("NoSuchKey", "missing cleanup object")));
    assert!(putAndDeleteObjectCheckKS3(&ctx, &put_mock, &options).is_err());
}

#[test]
fn put_input_and_error_code_helpers_match_go_fields() {
    let options = backuppb::S3 {
        Bucket: "bucket".to_owned(),
        Prefix: "prefix/".to_owned(),
        Acl: "private".to_owned(),
        Sse: "AES256".to_owned(),
        SseKmsKeyId: "kms-key".to_owned(),
        StorageClass: "STANDARD_IA".to_owned(),
        ..Default::default()
    };
    let input = buildPutObjectInputKS3(&options, "object", b"data");
    assert_eq!(input.bucket, "bucket");
    assert_eq!(input.key, "prefix/object");
    assert_eq!(input.body, b"data");
    assert_eq!(input.acl.as_deref(), Some("private"));
    assert_eq!(input.server_side_encryption.as_deref(), Some("AES256"));
    assert_eq!(input.sse_kms_key_id.as_deref(), Some("kms-key"));
    assert_eq!(input.storage_class.as_deref(), Some("STANDARD_IA"));
    assert_eq!(int64p(7), Some(7));
    assert_eq!(boolP(false), Some(false));
    assert!(maybeObjectAlreadyExists(&api_error(
        "ObjectAlreadyExists",
        "exists"
    )));
    assert!(maybeObjectAlreadyExists(&api_error(
        "ObjectAlreayExists",
        "exists"
    )));
}
