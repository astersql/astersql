// Copyright 2026 AsterSQL.
// Copyright 2025 PingCAP, Inc.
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

// Import Into 协议类型（proto）相关单元测试。
// 覆盖 data/index KV 组冲突计数合并，以及 `Checksum` 到 `KVChecksum` 的往返转换。
// KV 组（KV group）是按数据行与各索引划分的键值空间分区。

use crate::{Checksum, KVGroupConflictInfos, index_id_to_kv_group};
use astersql_ingestor_engineapi::ConflictInfo;

/// 验证 data 组冲突计数可累加、index 组按 index id 独立记账，以及 Checksum 字段往返一致。
#[test]
fn conflict_infos_merge_counts_and_checksum_round_trips() {
    let mut infos = KVGroupConflictInfos::default();
    infos.addDataConflictInfo(&ConflictInfo::default());
    assert!(infos.ConflictInfos.is_empty());
    // 首次写入 data 组冲突信息（Count=10）。
    infos.addDataConflictInfo(&ConflictInfo {
        Count: 10,
        ..ConflictInfo::default()
    });
    assert_eq!(infos.ConflictInfos.len(), 1);
    // index id=7 对应独立 KV 组，计数为 4。
    infos.addIndexConflictInfo(
        7,
        &ConflictInfo {
            Count: 4,
            ..ConflictInfo::default()
        },
    );
    assert_eq!(infos.ConflictInfos.len(), 2);
    // 再次写入 data 组，期望 Count 合并为 15。
    infos.addDataConflictInfo(&ConflictInfo {
        Count: 5,
        ..ConflictInfo::default()
    });
    assert_eq!(infos.ConflictInfos["data"].Count, 15);
    assert_eq!(infos.ConflictInfos[&index_id_to_kv_group(7)].Count, 4);
    infos.addDataConflictInfo(&ConflictInfo::default());
    assert_eq!(infos.ConflictInfos.len(), 2);
    assert_eq!(infos.ConflictInfos["data"].Count, 15);

    // Checksum 是可序列化的校验和摘要；ToKVChecksum 转为运行时 KVChecksum。
    let checksum = Checksum {
        Sum: 11,
        KVs: 12,
        Size: 13,
    };
    let kv = checksum.ToKVChecksum();
    assert_eq!(kv.Sum(), 11);
    assert_eq!(kv.SumKVS(), 12);
    assert_eq!(kv.SumSize(), 13);
}

#[test]
fn import_step_meta_decodes_persisted_chunks_and_result() {
    let mut meta = crate::ImportStepMeta::default();
    meta.ID = 3;
    meta.Chunks = vec![astersql_executor_importer::Chunk {
        Path: "file.csv".into(),
        FileSize: 19,
        ..Default::default()
    }];
    meta.Checksum.insert(
        7,
        crate::Checksum {
            Sum: 5,
            KVs: 2,
            Size: 9,
        },
    );
    meta.MaxIDs
        .insert(astersql_meta_autoid::AllocatorType::RowId, 42);
    let decoded = crate::ImportStepMeta::Unmarshal(&meta.Marshal().unwrap()).unwrap();
    assert_eq!(decoded.ID, 3);
    assert_eq!(decoded.Chunks[0].Path, "file.csv");
    assert_eq!(decoded.Chunks[0].FileSize, 19);
    assert_eq!(decoded.Checksum[&7].Sum, 5);
    assert_eq!(
        decoded.MaxIDs[&astersql_meta_autoid::AllocatorType::RowId],
        42
    );
}

#[test]
fn import_step_meta_rejects_go_int32_overflow_and_unknown_chunk_type() {
    assert!(
        crate::ImportStepMeta::Unmarshal(br#"{"ID":2147483648}"#)
            .err()
            .unwrap()
            .to_string()
            .contains("int32")
    );
    assert!(
        crate::ImportStepMeta::Unmarshal(br#"{"Chunks":[{"Type":99}]}"#)
            .err()
            .unwrap()
            .to_string()
            .contains("source type")
    );
}

#[test]
fn sorted_kv_meta_empty_summary_and_counter_overflow_match_go() {
    let empty = crate::new_sorted_kv_meta(&crate::WriterSummary {
        TotalSize: 8,
        TotalCnt: 9,
        ..Default::default()
    });
    assert_eq!(empty.TotalKVSize, 0);
    assert_eq!(empty.TotalKVCnt, 0);

    let mut meta = crate::SortedKVMeta {
        StartKey: vec![1],
        EndKey: vec![2],
        TotalKVSize: u64::MAX,
        TotalKVCnt: u64::MAX,
        ..Default::default()
    };
    meta.Merge(&crate::SortedKVMeta {
        StartKey: vec![1],
        EndKey: vec![3],
        TotalKVSize: 1,
        TotalKVCnt: 2,
        ..Default::default()
    });
    assert_eq!(meta.TotalKVSize, 0);
    assert_eq!(meta.TotalKVCnt, 1);
}

#[test]
#[allow(non_snake_case)]
fn TestPlanMetadataCompatibility() {
    let legacy = serde_json::json!({"DBName":"db","DBID":7,"FieldsTerminatedBy":",","LinesTerminatedBy":"\n","DataSourceType":"query","OnDupKey":"error"});
    let meta = crate::TaskMeta::Unmarshal(
        &serde_json::to_vec(&serde_json::json!({"Plan": legacy})).unwrap(),
    )
    .unwrap();
    assert_eq!(meta.Plan.LineFieldsInfo.FieldsTerminatedBy, ",");
    assert_eq!(meta.Plan.LineFieldsInfo.LinesTerminatedBy, "\n");
    let encoded: serde_json::Value = serde_json::from_slice(&meta.Marshal().unwrap()).unwrap();
    let plan = encoded["Plan"].as_object().unwrap();
    for (key, value) in legacy.as_object().unwrap() {
        assert_eq!(plan.get(key), Some(value), "{key}");
    }
    assert!(!plan.contains_key("LineFieldsInfo"));
    let old_rust = crate::TaskMeta::Unmarshal(br#"{"plan":{"db_name":"db","db_id":7,"fields_terminated_by":",","lines_terminated_by":"\n","data_source_type":"query","on_dup_key":"error"}}"#).unwrap();
    assert_eq!(old_rust.Plan.DBName, meta.Plan.DBName);
    assert_eq!(old_rust.Plan.DBID, meta.Plan.DBID);
    assert_eq!(old_rust.Plan.LineFieldsInfo, meta.Plan.LineFieldsInfo);
    assert_eq!(old_rust.Plan.DataSourceType, meta.Plan.DataSourceType);
    assert_eq!(old_rust.Plan.OnDupKey, meta.Plan.OnDupKey);
}
