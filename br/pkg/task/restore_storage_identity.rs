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

use parser_ast::misc::{InvalidURLPlaceholder, StorageUrl, redact_storage_query};

/// Preserve the legacy URL identity used by persisted restore checkpoints.
/// This identity can still contain secrets, so only use it as hash input.
pub(crate) fn storage_url_for_restore_hash(raw_url: &str) -> String {
    if !raw_url.contains("://") && !raw_url.contains('?') {
        return raw_url.to_owned();
    }
    let Some(parsed) = StorageUrl::parse(raw_url) else {
        return InvalidURLPlaceholder.to_owned();
    };
    let keys: &[&str] = match parsed.scheme() {
        "s3" | "ks3" | "oss" | "tos" => &[
            "access-key",
            "secret-access-key",
            "session-token",
            "sse-kms-context",
        ],
        "azure" | "azblob" => &["account-key", "encryption-key", "sas-token", "endpoint"],
        _ => return parsed.without_userinfo(parsed.query(), true),
    };
    let query = parsed
        .query()
        .and_then(|raw| redact_storage_query(raw, |key| Some(keys.contains(&key))));
    let bare_query = (parsed.query() == Some("")).then_some("");
    parsed.without_userinfo(query.as_deref().or(bare_query), false)
}
