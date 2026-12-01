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

#![allow(non_snake_case)]

use crate::reader::{decodePersistedRecord, extractDigest};
use crate::reader_projection::makeStmtRecordProjection;
use crate::testkit::STMT_SUMMARY_FILE_TEST_LOCK as FILE_TEST_LOCK;
use crate::*;
use std::collections::HashSet;
use std::fs;

fn projection_columns(names: &[&str]) -> Vec<model::ColumnInfo> {
    names
        .iter()
        .map(|name| {
            let mut column = model::ColumnInfo::default();
            column.Name.O = (*name).to_owned();
            column
        })
        .collect()
}

#[test]
fn TestHistoryProjection() {
    let record = StmtRecord {
        Begin: 1_672_128_520,
        End: 1_672_128_580,
        Digest: "digest".to_owned(),
        ExecCount: 2,
        NormalizedSQL: "select ? from t".to_owned(),
        BindingSQL: "select /*+ use_index(t, idx) */ ? from t".to_owned(),
        SampleSQL: "select 'sample' from t".to_owned(),
        PrevSQL: "select 'previous' from t".to_owned(),
        SamplePlan: "discarded plan".to_owned(),
        SampleBinaryPlan: "binary plan".to_owned(),
        PlanHint: "use_index(t, idx)".to_owned(),
        PlanCacheUnqualifiedLastReason: "plan cache reason".to_owned(),
        ..StmtRecord::default()
    };
    let raw = serde_json::to_vec(&record).unwrap();
    let projection =
        makeStmtRecordProjection(&projection_columns(&[DigestStr, StmtTypeStr, ExecCountStr]))
            .expect("narrow history query should use projected decoding");
    let filtered = projection.project(&raw).unwrap();
    let projected: StmtRecord = serde_json::from_slice(&filtered).unwrap();

    assert_eq!(projected.Digest, record.Digest);
    assert_eq!(projected.ExecCount, record.ExecCount);
    assert!(projected.NormalizedSQL.is_empty());
    assert!(projected.BindingSQL.is_empty());
    assert!(projected.SampleSQL.is_empty());
    assert!(projected.PrevSQL.is_empty());
    assert!(projected.SamplePlan.is_empty());
    assert!(projected.SampleBinaryPlan.is_empty());
    assert!(projected.PlanHint.is_empty());
    assert!(projected.PlanCacheUnqualifiedLastReason.is_empty());

    let selected =
        makeStmtRecordProjection(&projection_columns(&[DigestTextStr, QuerySampleTextStr]))
            .unwrap();
    let selected: StmtRecord = serde_json::from_slice(&selected.project(&raw).unwrap()).unwrap();
    assert_eq!(selected.NormalizedSQL, record.NormalizedSQL);
    assert_eq!(selected.SampleSQL, record.SampleSQL);
    assert!(selected.BindingSQL.is_empty());

    let plan = makeStmtRecordProjection(&projection_columns(&[PlanStr])).unwrap();
    let plan: StmtRecord = serde_json::from_slice(&plan.project(&raw).unwrap()).unwrap();
    assert_eq!(plan.SamplePlan, record.SamplePlan);
    assert_eq!(plan.NormalizedSQL, record.NormalizedSQL);
    assert!(plan.SampleSQL.is_empty());

    let all_text = projection_columns(&[
        DigestTextStr,
        BindingDigestTextStr,
        QuerySampleTextStr,
        PrevSampleTextStr,
        PlanStr,
        BinaryPlan,
        PlanHint,
        PlanCacheUnqualifiedLastReasonStr,
    ]);
    assert!(makeStmtRecordProjection(&all_text).is_none());

    let go_raw = br#"{"normalized_sql":"go normalized","binding_sql":"go binding","sample_sql":"go sample","prev_sql":"go previous","sample_plan":"go plan","sample_binary_plan":"go binary","plan_hint":"go hint","plan_cache_unqualified_last_reason":"go reason"}"#;
    let selected =
        makeStmtRecordProjection(&projection_columns(&[DigestTextStr, QuerySampleTextStr]))
            .unwrap();
    let selected: StmtRecord = serde_json::from_slice(&selected.project(go_raw).unwrap()).unwrap();
    assert_eq!(selected.NormalizedSQL, "go normalized");
    assert_eq!(selected.SampleSQL, "go sample");
    assert!(selected.BindingSQL.is_empty());
    let full: StmtRecord = serde_json::from_slice(go_raw).unwrap();
    assert_eq!(full.BindingSQL, "go binding");
    assert_eq!(full.PrevSQL, "go previous");
    assert_eq!(full.SampleBinaryPlan, "go binary");
    assert_eq!(full.PlanCacheUnqualifiedLastReason, "go reason");
}

fn decode_projected(
    raw: &[u8],
    columns: &[model::ColumnInfo],
) -> Result<crate::reader::stmtPersistedRecord, serde_json::Error> {
    let projection = makeStmtRecordProjection(columns).unwrap();
    let projected = projection.project(raw)?;
    decodePersistedRecord(&projected, extractDigest(raw))
}

#[test]
fn TestHistoryProjectionJSONCompatibility() {
    let columns = projection_columns(&[DigestStr]);
    for raw in [
        br#"{"begin":1,"end":2,"digest":"d","sample_sql":"text","NormalizedSQL":"normalized","AuthUsers":["user"]}"#.as_slice(),
        br#"{"digest":"old","digest":"new","sample_sql":"old","sample_sql":"new"}"#.as_slice(),
        br#"{"digest":"d","sample_sql":"old","sample_sql":null}"#.as_slice(),
        br#"{"digest":"d","evicted":true,"sample_sql":"text"}"#.as_slice(),
        br#"{"digest":"d","unknown":{"nested":[true,null,1]},"sample_sql":"text"}"#.as_slice(),
        br#"{"digest":"d","sample_s_q_l":"legacy"}"#.as_slice(),
        br#"{"digest":"d","sample_sql":   "spaced"}"#.as_slice(),
        br#"null"#.as_slice(),
        br#"{"sample_sql":123}"#.as_slice(),
        br#"{"NormalizedSQL":false}"#.as_slice(),
        br#"{"sample_sql":"valid","exec_count":"invalid"}"#.as_slice(),
        br#"{"sample_sql":"bad\xescape"}"#.as_slice(),
        br#"{"sample_sql":"truncated"#.as_slice(),
        br#"{"sample_sql":"valid"} trailing"#.as_slice(),
    ] {
        let full = decodePersistedRecord(raw, extractDigest(raw));
        let projected = decode_projected(raw, &columns);
        assert_eq!(
            full.is_ok(),
            projected.is_ok(),
            "record acceptance changed for {}",
            String::from_utf8_lossy(raw)
        );
        if let (Ok(full), Ok(projected)) = (full, projected) {
            assert_eq!(full.evicted, projected.evicted);
            assert_eq!(full.record.Digest, projected.record.Digest);
            assert_eq!(full.record.AuthUsers, projected.record.AuthUsers);
            assert!(projected.record.NormalizedSQL.is_empty());
            assert!(projected.record.SampleSQL.is_empty());
        }
    }

    let invalid_utf8 = b"{\"digest\":\"a\xffb\",\"sample_sql\":\"text\"}";
    let projected = decode_projected(invalid_utf8, &columns).unwrap();
    assert_eq!(projected.record.Digest, "a\u{fffd}b");
    assert!(projected.record.SampleSQL.is_empty());
}

fn read_all_rows(reader: &mut HistoryReader) -> Vec<Vec<types::Datum>> {
    let mut rows = Vec::new();
    while let Some(batch) = reader.Rows().unwrap() {
        rows.extend(batch);
    }
    reader.Close().unwrap();
    rows
}

#[test]
fn TestHistoryProjectionReader() {
    let _guard = FILE_TEST_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let active = dir.path().join("tidb-statements.log");
    setStmtSummaryFilename(&active);
    let long_sample = "s".repeat(32_768);
    let long_plan = "p".repeat(32_768);
    let lines = [
        format!(r#"{{"begin":1672128520,"end":1672128580,"digest":"d","StmtType":"Select","exec_count":2,"AuthUsers":["alice"],"sample_sql":"{long_sample}","SampleBinaryPlan":"{long_plan}"}}"#),
        r#"{"begin":1672128520,"end":1672128580,"digest":"d","exec_count":3,"AuthUsers":["bob"]}"#.to_owned(),
        r#"{"begin":1672128520,"end":1672128580,"digest":"d","exec_count":4,"AuthUsers":["alice"],"evicted":true}"#.to_owned(),
        r#"{"begin":1672128520,"end":1672128580,"digest":"d","exec_count":5,"AuthUsers":["alice"],"sample_sql":123}"#.to_owned(),
        r#"{"begin":1672128520,"end":1672128580,"digest":"other","exec_count":6,"AuthUsers":["alice"]}"#.to_owned(),
        r#"{"begin":1672128520,"end":1672128580,"digest":"miss","DIGEST":"d","StmtType":"Select","exec_count":7,"AuthUsers":["alice"]}"#.to_owned(),
    ];
    fs::write(&active, lines.join("\n") + "\n").unwrap();

    let columns = projection_columns(&[DigestStr, StmtTypeStr, ExecCountStr]);
    let mut reader = NewHistoryReader(
        &columns,
        "",
        chrono_tz::UTC,
        Some("alice".to_owned()),
        false,
        Some(HashSet::from(["d".to_owned()])),
        vec![StmtTimeRange {
            Begin: 1_672_128_520,
            End: 1_672_128_580,
        }],
        2,
    )
    .unwrap();
    let rows = read_all_rows(&mut reader);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row[0].GetString() == "d"));
    let mut counts: Vec<_> = rows.iter().map(|row| row[2].GetInt64()).collect();
    counts.sort_unstable();
    assert_eq!(counts, [2, 7]);
}

#[test]
fn BenchmarkHistoryProjection() {
    for size in [1_024, 32_768] {
        let raw = serde_json::to_vec(&StmtRecord {
            Digest: "digest".to_owned(),
            StmtType: "Select".to_owned(),
            ExecCount: 10,
            NormalizedSQL: "select ? from t".to_owned(),
            SampleSQL: "s".repeat(size),
            SamplePlan: "p".repeat(size),
            ..StmtRecord::default()
        })
        .unwrap();
        for names in [
            vec![StmtTypeStr],
            vec![DigestStr, DigestTextStr],
            vec![DigestStr, ExecCountStr, SumLatencyStr],
            vec![QuerySampleTextStr],
            vec![PlanStr],
        ] {
            let projection = makeStmtRecordProjection(&projection_columns(&names)).unwrap();
            let projected = projection.project(&raw).unwrap();
            let decoded: StmtRecord = serde_json::from_slice(&projected).unwrap();
            assert_eq!(decoded.Digest, "digest");
            assert!(projected.len() <= raw.len());
        }
    }
}

#[test]
fn BenchmarkHistoryReaderProjection() {
    let _guard = FILE_TEST_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let active = dir.path().join("tidb-statements.log");
    setStmtSummaryFilename(&active);
    let mut contents = String::new();
    for index in 0..32 {
        let line = serde_json::to_string(&StmtRecord {
            Begin: 1,
            End: 2,
            Digest: format!("digest-{index}"),
            ExecCount: 10,
            SampleSQL: "s".repeat(32_768),
            SampleBinaryPlan: "p".repeat(32_768),
            ..StmtRecord::default()
        })
        .unwrap();
        contents.push_str(&line);
        contents.push('\n');
    }
    fs::write(&active, contents).unwrap();

    for all_text in [false, true] {
        let mut columns = projection_columns(&[DigestStr, ExecCountStr]);
        if all_text {
            columns.extend(projection_columns(&[
                DigestTextStr,
                BindingDigestTextStr,
                QuerySampleTextStr,
                PrevSampleTextStr,
                PlanStr,
                BinaryPlan,
                PlanHint,
                PlanCacheUnqualifiedLastReasonStr,
            ]));
        }
        let mut reader =
            NewHistoryReader(&columns, "", chrono_tz::UTC, None, true, None, vec![], 2).unwrap();
        let rows = read_all_rows(&mut reader);
        assert_eq!(rows.len(), 32);
        assert!(rows.iter().all(|row| row[1].GetInt64() == 10));
    }
}

#[test]
fn BenchmarkHistoryProjectionMetadata() {
    let text_columns = [
        DigestTextStr,
        BindingDigestTextStr,
        QuerySampleTextStr,
        PrevSampleTextStr,
        PlanStr,
        BinaryPlan,
        PlanHint,
        PlanCacheUnqualifiedLastReasonStr,
    ];
    let mut masks = HashSet::new();
    for mask in 0..(1_usize << text_columns.len()) {
        let names: Vec<_> = text_columns
            .iter()
            .enumerate()
            .filter_map(|(index, name)| (mask & (1 << index) != 0).then_some(*name))
            .collect();
        if let Some(projection) = makeStmtRecordProjection(&projection_columns(&names)) {
            masks.insert(projection.selectedMask());
        }
    }
    assert!(masks.len() <= 255);
    assert_eq!(
        std::mem::size_of::<crate::reader_projection::StmtRecordProjection>(),
        1
    );
}

#[test]
fn BenchmarkHistoryProjectionCached() {
    let columns = projection_columns(&[DigestStr, ExecCountStr]);
    let projection = makeStmtRecordProjection(&columns).unwrap();
    for _ in 0..10_000 {
        assert_eq!(makeStmtRecordProjection(&columns), Some(projection));
    }
}
