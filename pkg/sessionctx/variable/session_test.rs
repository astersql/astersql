// Copyright 2026 AsterSQL.
// Copyright 2015 PingCAP, Inc.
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

use super::{LazyStmtText, PlanCacheParamList, RetryInfo, SessionVars};
use crate::vardef;

#[test]
fn unchanged_lock_keys_preserve_binary_record_key_bytes_and_modes() {
    let vars = SessionVars::new();
    let shared = [0x74, 0xff, 0x00, 0x31];
    let exclusive = [0x74, 0xfe, 0x00, 0x31];
    vars.TxnCtx.AddUnchangedKeyForLock(&shared, true);
    vars.TxnCtx.AddUnchangedKeyForLock(&exclusive, false);
    assert_eq!(
        vars.TxnCtx.CollectUnchangedKeysForSLock(Vec::new()),
        vec![shared.to_vec()]
    );
    assert_eq!(
        vars.TxnCtx.CollectUnchangedKeysForXLock(Vec::new()),
        vec![exclusive.to_vec()]
    );
}

#[test]
fn status_counters_use_the_go_hot_path_fields() {
    let mut vars = SessionVars::new();
    vars.SysWarningCount = 12;
    vars.SysErrorCount = 7;

    assert_eq!(
        vars.GetSystemVar(vardef::WarningCount).as_deref(),
        Some("12")
    );
    assert_eq!(vars.GetSystemVar(vardef::ErrorCount).as_deref(), Some("7"));
}

#[test]
fn lazy_statement_text_includes_arguments_and_applies_redaction() {
    let mut params = PlanCacheParamList::new();
    params.Append(&["1".to_owned(), "secret".to_owned()]);

    let mut text = LazyStmtText::default();
    text.Update("OFF", "select ?, ?", Some(&params));
    assert_eq!(text.String(), "select ?, ? [arguments: 1, secret]");

    text.Update("ON", "select ?", Some(&params));
    assert_eq!(text.String(), "");

    text.Update("MARKER", "select ?", Some(&params));
    assert_eq!(text.String(), "‹select ? [arguments: 1, secret]›");

    params.SetForNonPrepCache(true);
    text.Update("OFF", "select ?", Some(&params));
    assert_eq!(text.String(), "select ?");
}

#[test]
fn retry_id_cursor_can_be_reset_through_shared_session_variables() {
    let mut vars = SessionVars::new();
    vars.RetryInfo.AddAutoIncrementID(17);
    vars.RetryInfo.AddAutoRandomID(23);
    assert_eq!(vars.RetryInfo.GetCurrAutoIncrementID(), (17, true));
    assert_eq!(vars.RetryInfo.GetCurrAutoRandomID(), (23, true));
    let shared = std::sync::Arc::new(vars);
    shared.RetryInfo.ResetOffset();
    let mut copy: RetryInfo = shared.RetryInfo.clone();
    assert_eq!(copy.GetCurrAutoIncrementID(), (17, true));
    assert_eq!(copy.GetCurrAutoRandomID(), (23, true));
}

#[test]
fn test_prepare_dedup_cache_key_commit_b0f09ba() {
    let key = |client| {
        super::PrepareDedupCacheKey(
            b"\xd6\xd0",
            "utf8mb4",
            "utf8mb4_bin",
            "db",
            client,
            0x0807060504030201,
        )
    };
    assert_eq!(
        key("gbk"),
        b"\xd6\xd0\0utf8mb4\0utf8mb4_bin\0db\0gbk\0\x01\x02\x03\x04\x05\x06\x07\x08"
    );
    assert_ne!(key("gbk"), key("latin1"));
    assert_ne!(key("gbk"), key(""));
}

#[test]
fn test_session_vars_commit_c09f627() {
    use model::{ColumnInfo, HypoIndexInfo, IndexColumn, IndexInfo, TableInfo, ast::NewCIStr};
    let vars = SessionVars::new();
    let table = TableInfo {
        Name: NewCIStr("T"),
        Columns: vec![ColumnInfo::New(4, NewCIStr("c"))],
        MaxColumnID: 12,
        ..Default::default()
    };
    let make = |name: &str| {
        let mut hidden = ColumnInfo::New(13, NewCIStr(&format!("_V$_{name}_0")));
        hidden.Hidden = true;
        hidden.Offset = 1;
        HypoIndexInfo {
            IndexInfo: IndexInfo {
                Name: NewCIStr(name),
                Table: table.Name.clone(),
                Columns: vec![
                    IndexColumn {
                        Name: hidden.Name.clone(),
                        Offset: 1,
                        ..Default::default()
                    },
                    IndexColumn {
                        Name: NewCIStr("C"),
                        Offset: 9,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            HiddenColumns: vec![hidden],
        }
    };
    vars.add_hypo_index("Test", make("z")).unwrap();
    vars.add_hypo_index("Test", make("A")).unwrap();
    assert!(vars.add_hypo_index("test", make("a")).is_err());
    let (private, indexes) = vars.GetHypoIndexTableInfo("test", &table);
    let private = private.unwrap();
    assert_eq!(indexes[0].Name.O, "A");
    assert_eq!(indexes[1].Columns[0].Offset, 2);
    assert_eq!(indexes[1].Columns[1].Offset, 0);
    assert_eq!(private.Columns[2].ID, 14);
    assert_eq!(private.Columns[2].State, model::StatePublic);
    assert_eq!(private.MaxColumnID, 14);
    assert!(vars.GetHypoIndexTableInfo("test", &private).0.is_none());
    vars.HypoIndexes
        .write()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .get_mut("t")
        .unwrap()
        .remove("a");
    let (private, indexes) = vars.GetHypoIndexTableInfo("test", &table);
    assert_eq!(indexes[0].Columns[0].Offset, 1);
    assert_eq!(private.unwrap().Columns[1].ID, 13);
    assert_eq!(table.Columns.len(), 1);
    assert_eq!(table.MaxColumnID, 12);
}
