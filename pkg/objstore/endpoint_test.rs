// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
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

use crate::azblob::{AzureBlobStorageConfig, StorageOptions, new_azure_blob_storage};
use crate::gcs::{GCSConfig, new_gcs_storage};
use crate::parse::{ParseBackend, StorageBackend};

#[test]
fn test_malformed_endpoint_does_not_leak_credentials() {
    for endpoint in [
        "https://FAKE_USER:FAKE_PASS@host/path%zz?sig=FAKE_SIGNATURE",
        "https://FAKE_USER:FAKE_PASS@host:badport/path?sig=FAKE_SIGNATURE",
        "https://FAKE_USER:FAKE_PASS@host/path\n?sig=FAKE_SIGNATURE",
    ] {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("account-name", "fake")
            .append_pair("sas-token", "FAKE_SAS")
            .append_pair("endpoint", endpoint)
            .finish();
        let opts = StorageOptions {
            no_credentials: true,
            ..Default::default()
        };

        for (scheme, provider) in [
            ("azure", "Azure"),
            ("gcs", "GCS"),
            ("s3", "S3"),
            ("ks3", "S3"),
            ("oss", "S3"),
            ("tos", "S3"),
        ] {
            let backend = ParseBackend(&format!("{scheme}://bucket/prefix?{query}"), None);
            let error = match scheme {
                "azure" => {
                    let StorageBackend::AzureBlobStorage(blob) = backend.unwrap() else {
                        panic!("Azure backend was not parsed");
                    };
                    new_azure_blob_storage(
                        AzureBlobStorageConfig {
                            endpoint: blob.endpoint,
                            bucket: blob.bucket,
                            account_name: blob.account_name,
                            access_sig: blob.access_sig,
                            ..Default::default()
                        },
                        &opts,
                    )
                    .err()
                    .expect("Azure constructor must reject malformed endpoint")
                }
                "gcs" => {
                    let StorageBackend::Gcs(gcs) = backend.unwrap() else {
                        panic!("GCS backend was not parsed");
                    };
                    new_gcs_storage(
                        GCSConfig {
                            endpoint: gcs.endpoint,
                            bucket: gcs.bucket,
                            ..Default::default()
                        },
                        &opts,
                    )
                    .err()
                    .expect("GCS constructor must reject malformed endpoint")
                }
                _ => backend.unwrap_err(),
            };
            let expected = format!("invalid {provider} endpoint URL");
            assert_eq!(error.to_string(), expected);
            for message in [
                format!("{error}"),
                format!("{error:#}"),
                format!("{error:?}"),
            ] {
                assert!(message.contains(&expected), "{message}");
                assert!(!message.contains("FAKE_"), "{message}");
            }
            assert!(format!("{error:#}").contains("BR:ExternalStorage:ErrStorageInvalidConfig"));
        }
    }
}

#[test]
fn TestMalformedS3BackendDoesNotLeakCredentials() {
    for endpoint in [
        "https://FAKE_USER:FAKE_PASS@host/path%zz?sig=FAKE_SIG",
        "https://host:badport/?FAKE_SIG",
        "https://host/path/FAKE_SIG",
    ] {
        let backend = StorageBackend::S3(crate::parse::S3 {
            bucket: "bucket".into(),
            provider: s3like::TOSProvider.into(),
            endpoint: endpoint.into(),
            ..Default::default()
        });
        let err = crate::storage::NewWithDefaultOpt(&Default::default(), &backend)
            .err()
            .unwrap();
        assert!(err.to_string().contains("invalid TOS endpoint URL"));
        assert!(!format!("{err:?}").contains("FAKE_"));
    }
}
