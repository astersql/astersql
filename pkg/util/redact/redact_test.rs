// Copyright 2026 AsterSQL.
// Copyright 2024 PingCAP, Inc.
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

// 脱敏 API 基础单元测试（对齐 Go `redact_test`）。
//
// 覆盖：String/Stringer 三种模式、DeRedact 标记解析与未闭合边界，
// 以及 InitRedact 全局开关对 Value/Key 的影响（经 REDACT_TEST_LOCK 串行化）。

use std::io::Cursor;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use crate::REDACT_TEST_LOCK;
use crate::{
    DeRedact, DeRedactFile, FmtStringer, InitRedact, Key, LockInfo, LockInfoWithMode, RegionError,
    SetRedactMode, String as RedactString, Stringer, Value,
};

#[cfg(unix)]
unsafe extern "C" {
    fn umask(mask: u32) -> u32;
}

/// 测试用 Stringer，返回固定字符串值。
struct TestStringer {
    value: String,
}

impl FmtStringer for TestStringer {
    fn String(&self) -> String {
        self.value.clone()
    }
}

/// 验证 String 与 Stringer 在 OFF/ON/MARKER 下输出一致。
#[test]
fn test_redact() {
    let cases = [
        ("OFF", "fxcv", "fxcv"),
        ("OFF", "f‹xcv", "f‹xcv"),
        ("ON", "f‹xcv", ""),
        ("MARKER", "f‹xcv", "‹f‹‹xcv›"),
        ("MARKER", "f›xcv", "‹f››xcv›"),
    ];

    for (mode, input, output) in cases {
        assert_eq!(RedactString(mode, input), output);
        assert_eq!(
            Stringer(
                mode,
                &TestStringer {
                    value: input.to_owned()
                },
            )
            .String(),
            output
        );
    }
}

/// 验证 DeRedact 对成对/未闭合标记及转义边界的处理。
#[test]
fn test_de_redact() {
    let cases = [
        (true, "‹fxcv›ggg", "?ggg"),
        (false, "‹fxcv›ggg", "fxcvggg"),
        (true, "fxcv", "fxcv"),
        (false, "fxcv", "fxcv"),
        (true, "‹fxcv›ggg‹fxcv›eee", "?ggg?eee"),
        (false, "‹fxcv›ggg‹fxcv›eee", "fxcvgggfxcveee"),
        (true, "‹›", "?"),
        (false, "‹›", ""),
        (true, "gg‹ee", "gg‹ee"),
        (false, "gg‹ee", "gg‹ee"),
        (true, "gg›ee", "gg›ee"),
        (false, "gg›ee", "gg›ee"),
        (true, "gg‹ee‹ee", "gg‹ee‹ee"),
        (false, "gg‹ee‹gg", "gg‹ee‹gg"),
        (true, "gg›ee›gg", "gg›ee›gg"),
        (false, "gg›ee›ee", "gg›ee›ee"),
    ];

    for (remove, input, output) in cases {
        let mut writer = Vec::new();
        DeRedact(remove, Cursor::new(input), &mut writer, "").expect("DeRedact should not fail");
        assert_eq!(String::from_utf8(writer).unwrap(), output);
    }
}

/// 验证 InitRedact 后 Value/Key 在开关开闭时的输出差异。
#[test]
fn test_redact_init_and_value_and_key() {
    let _guard = REDACT_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let redacted = "?";
    let secret = "secret";

    InitRedact(false);
    assert_eq!(Value(secret), secret);
    assert_eq!(Key(secret.as_bytes()), "736563726574");

    InitRedact(true);
    assert_eq!(Value(secret), redacted);
    assert_eq!(Key(secret.as_bytes()), redacted);

    InitRedact(false);
}

/// Go `TestRedactLockInfo`: all key-bearing fields, including nested shared
/// locks, are masked lazily without changing the original protobuf.
#[test]
#[allow(non_snake_case)]
fn TestRedactLockInfo() {
    use kvproto::kvrpcpb;

    let _guard = REDACT_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut nested = kvrpcpb::LockInfo::new();
    nested.set_primary_lock(b"nested-primary-secret".to_vec());
    nested.set_key(b"nested-key-secret".to_vec());
    nested.set_secondaries(vec![b"nested-secondary-secret".to_vec()].into());
    nested.set_lock_version(43);

    let mut lock = kvrpcpb::LockInfo::new();
    lock.set_primary_lock(b"primary-secret".to_vec());
    lock.set_key(b"key-secret".to_vec());
    lock.set_secondaries(vec![b"secondary-secret".to_vec()].into());
    lock.set_lock_version(42);
    lock.set_lock_ttl(3000);
    lock.set_shared_lock_infos(vec![nested].into());
    let original = lock.clone();

    SetRedactMode("OFF");
    let plain = format!("{lock:?}");
    assert_eq!(LockInfo(&lock).String(), plain);

    SetRedactMode("ON");
    let redacted = LockInfo(&lock).String();
    assert_ne!(redacted, plain);
    assert!(redacted.contains("3F"), "{redacted}");
    assert!(redacted.contains("42"));
    assert!(redacted.contains("3000"));
    assert!(redacted.contains("43"));
    assert_eq!(lock, original);

    for (global, mode, masked) in [
        ("OFF", "", false),
        ("OFF", "OFF", false),
        ("OFF", "ON", true),
        ("OFF", "MARKER", true),
        ("ON", "OFF", true),
        ("MARKER", "OFF", true),
    ] {
        SetRedactMode(global);
        let rendered = LockInfoWithMode(&lock, mode).String();
        assert_eq!(rendered == redacted, masked, "{global}/{mode}");
        assert_eq!(lock, original);
    }

    // The formatter observes process-global state when it is rendered, not when
    // it is constructed; delayed callbacks therefore use the current mode.
    SetRedactMode("OFF");
    let lazy = LockInfoWithMode(&lock, "OFF");
    assert_eq!(lazy.String(), plain);
    SetRedactMode("MARKER");
    assert_eq!(lazy.String(), redacted);
    SetRedactMode("OFF");
}

/// Go `TestRedactRegionError`: redact top-level messages and every key-bearing
/// nested field while retaining non-sensitive region diagnostics.
#[test]
#[allow(non_snake_case)]
fn TestRedactRegionError() {
    use kvproto::{encryptionpb, errorpb, metapb};

    let _guard = REDACT_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut encryption = encryptionpb::EncryptionMeta::new();
    encryption.set_key_id(31);
    encryption.set_iv(b"iv-secret".to_vec());
    let mut region = metapb::Region::new();
    region.set_id(2);
    region.set_start_key(b"start-secret".to_vec());
    region.set_end_key(b"end-secret".to_vec());
    region.set_encryption_meta(encryption);
    let mut epoch = errorpb::EpochNotMatch::new();
    epoch.set_current_regions(vec![region].into());

    let mut key_error = errorpb::KeyNotInRegion::new();
    key_error.set_key(b"key-secret".to_vec());
    key_error.set_start_key(b"key-start-secret".to_vec());
    key_error.set_end_key(b"key-end-secret".to_vec());
    key_error.set_region_id(4);

    let mut bucket = errorpb::BucketVersionNotMatch::new();
    bucket.set_version(5);
    bucket.set_keys(vec![b"bucket-secret".to_vec(), Vec::new()].into());

    let mut region_error = errorpb::Error::new();
    region_error.set_message("message-secret".to_owned());
    region_error.set_epoch_not_match(epoch);
    region_error.set_key_not_in_region(key_error);
    region_error.set_bucket_version_not_match(bucket);
    let original = region_error.clone();

    SetRedactMode("OFF");
    let plain = format!("{region_error:?}");
    assert_eq!(RegionError(&region_error), plain);
    SetRedactMode("ON");
    let rendered = RegionError(&region_error);
    assert!(!rendered.contains("secret"));
    assert_ne!(rendered, plain);
    assert!(rendered.contains('?'), "{rendered}");
    assert!(rendered.contains("31"));
    assert!(rendered.contains("4"));
    assert!(rendered.contains("5"));
    assert_eq!(region_error, original);

    SetRedactMode("MARKER");
    assert!(!RegionError(&region_error).contains("secret"));
    assert_eq!(region_error, original);
    SetRedactMode("OFF");
}

/// Go 以 0644 创建输出文件；即使进程 umask 允许更多权限也不能放宽。
#[cfg(unix)]
#[test]
fn test_de_redact_file_uses_go_output_permissions() {
    let _guard = REDACT_TEST_LOCK.lock().unwrap();
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("astersql-redact-{}-{unique}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let input = dir.join("input.log");
    let output = dir.join("output.log");
    std::fs::write(&input, "‹secret›").unwrap();

    // SAFETY: 测试锁串行化本 crate 中依赖进程全局状态的测试，并立即恢复原 umask。
    let previous_umask = unsafe { umask(0) };
    let result = DeRedactFile(false, input.to_str().unwrap(), output.to_str().unwrap());
    // SAFETY: 恢复上面保存的进程 umask。
    unsafe { umask(previous_umask) };
    result.unwrap();

    assert_eq!(
        std::fs::metadata(&output).unwrap().permissions().mode() & 0o777,
        0o644
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn port_cb395494e6_task_info_context_and_token_redacted_without_mutation() {
    use kvproto::brpb as backup;
    for configured in [false, true] {
        let mut info = backup::StreamBackupTaskInfo::default();
        let mut backend = backup::StorageBackend::default();
        let mut s3 = backup::S3::default();
        s3.session_token = if configured {
            "token-secret".into()
        } else {
            String::new()
        };
        s3.sse_kms_encryption_context = if configured {
            "context-secret".into()
        } else {
            String::new()
        };
        backend.set_s3(s3.clone());
        info.set_storage(backend);
        // The new field also survives the real snapshot BackupRequest wire codec.
        let mut request = backup::BackupRequest::default();
        request.set_storage_backend(info.get_storage().clone());
        let wire = protobuf::Message::write_to_bytes(&request).unwrap();
        let restored: backup::BackupRequest = protobuf::parse_from_bytes(&wire).unwrap();
        assert_eq!(restored.get_storage_backend().get_s3(), &s3);
        let rendered = crate::TaskInfoRedacted { Info: Some(&info) }.String();
        assert!(!rendered.contains("token-secret"));
        assert!(!rendered.contains("context-secret"));
        assert_eq!(info.get_storage().get_s3(), &s3);
        if !configured {
            assert!(!rendered.contains("session_token"));
            assert!(!rendered.contains("sse_kms_encryption_context"));
        }
    }
}

#[test]
fn test_task_info_s3_credentials_redacted() {
    use kvproto::brpb as backup;
    for (endpoint, expected) in [
        (
            "https://FAKE_USER:FAKE_PASS@host/path?sig=FAKE_SIGNATURE#FAKE_FRAGMENT",
            "https://host/path",
        ),
        (
            "https://FAKE_USER:FAKE_PASS@host/path%zz?sig=FAKE_SIGNATURE",
            "(invalid URL)",
        ),
    ] {
        let mut s3 = backup::S3::default();
        s3.endpoint = endpoint.into();
        s3.access_key = "FAKE_AK".into();
        s3.secret_access_key = "FAKE_SK".into();
        s3.session_token = "FAKE_STS".into();
        let mut gcs = backup::Gcs::default();
        gcs.endpoint = endpoint.into();
        gcs.credentials_blob = "FAKE_BLOB".into();
        let mut azure = backup::AzureBlobStorage::default();
        azure.endpoint = endpoint.into();
        azure.shared_key = "FAKE_SHARED_KEY".into();
        azure.access_sig = "FAKE_SAS".into();
        for backend in [
            backup::StorageBackend_oneof_backend::S3(s3),
            backup::StorageBackend_oneof_backend::Gcs(gcs),
            backup::StorageBackend_oneof_backend::AzureBlobStorage(azure),
        ] {
            let mut storage = backup::StorageBackend::default();
            let is_s3 = matches!(&backend, backup::StorageBackend_oneof_backend::S3(_));
            storage.backend = Some(backend);
            let mut info = backup::StreamBackupTaskInfo::default();
            info.set_storage(storage);
            let original = info.clone();
            let output = crate::TaskInfoRedacted { Info: Some(&info) }.String();
            assert!(
                output.contains(&format!("endpoint: \"{expected}\"")),
                "{output}"
            );
            assert!(!output.contains("FAKE_"), "{output}");
            if is_s3 {
                assert!(output.contains("session_token: \"[REDACTED]\""), "{output}");
            }
            assert_eq!(info, original);
        }
    }
}

#[test]
fn test_task_info_encryption_credentials_redacted() {
    use kvproto::{brpb as backup, encryptionpb};
    use protobuf::Message;

    let mut plaintext = backup::CipherInfo::default();
    plaintext.cipher_key = b"FAKE_DATA_KEY_01234567890123456789".to_vec();
    let mut plaintext_config = backup::StreamBackupTaskSecurityConfig::default();
    plaintext_config.set_plaintext_data_key(plaintext);

    let mut aws = encryptionpb::AwsKms::default();
    aws.access_key = "FAKE_KMS_ACCESS".into();
    aws.secret_access_key = "FAKE_KMS_SECRET".into();
    let mut azure = encryptionpb::AzureKms::default();
    azure.client_secret = "FAKE_AZURE_SECRET".into();
    azure.client_certificate = "FAKE_CERTIFICATE".into();
    azure.client_certificate_password = "FAKE_CERT_PASSWORD".into();
    let mut gcp = encryptionpb::GcpKms::default();
    gcp.credential = "FAKE_GCP_CREDENTIAL".into();

    let mut aws_kms = encryptionpb::MasterKeyKms::default();
    aws_kms.vendor = "aws".into();
    aws_kms.set_aws_kms(aws);
    let mut azure_kms = encryptionpb::MasterKeyKms::default();
    azure_kms.vendor = "azure".into();
    azure_kms.set_azure_kms(azure);
    let mut gcp_kms = encryptionpb::MasterKeyKms::default();
    gcp_kms.vendor = "gcp".into();
    gcp_kms.set_gcp_kms(gcp);
    let mut master_keys = backup::MasterKeyConfig::default();
    for kms in [aws_kms, azure_kms, gcp_kms] {
        let mut key = encryptionpb::MasterKey::default();
        key.set_kms(kms);
        master_keys.mut_master_keys().push(key);
    }
    let mut kms_config = backup::StreamBackupTaskSecurityConfig::default();
    kms_config.set_master_key_config(master_keys);

    struct RestoreMode(String);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            SetRedactMode(&self.0);
        }
    }
    let _guard = REDACT_TEST_LOCK.lock().unwrap();
    let _restore_mode = RestoreMode(crate::RedactMode());
    for enabled in [false, true] {
        InitRedact(enabled);
        for config in [None, Some(&plaintext_config), Some(&kms_config)] {
            let mut info = backup::StreamBackupTaskInfo::default();
            info.set_name("backup-task".into());
            let mut storage = backup::StorageBackend::default();
            let mut s3 = backup::S3::default();
            s3.bucket = "backup-bucket".into();
            s3.session_token = "FAKE_SESSION_TOKEN".into();
            storage.set_s3(s3);
            info.set_storage(storage);
            if let Some(config) = config {
                info.set_security_config(config.clone());
            }
            let original = info.write_to_bytes().unwrap();
            let output = crate::TaskInfoRedacted { Info: Some(&info) }.String();
            assert!(!output.contains("FAKE_"), "{output}");
            assert!(!output.contains("security_config"), "{output}");
            assert!(output.contains("backup-task"), "{output}");
            assert!(output.contains("backup-bucket"), "{output}");
            assert_eq!(info.write_to_bytes().unwrap(), original);
        }
    }
}
