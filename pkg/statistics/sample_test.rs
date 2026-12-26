// Copyright 2026 AsterSQL.
// Copyright 2017 PingCAP, Inc.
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

// 采样相关单元测试：蓄水池采样、加权行采样、合并、NDV 与 protobuf 往返。

use crate::*;

/// 验证 SampleCollector 蓄水池容量与 ToProto/FromProto 往返一致性。
#[test]
fn sample_collector_reservoir_and_proto_round_trip() {
    let context = stmtctx::NewStmtCtx();
    let mut collector = SampleCollector::New(3, 128);
    for value in 0..10 {
        collector
            .Collect(&context, types::NewBytesDatum(vec![value]))
            .unwrap();
    }
    assert_eq!(collector.Count, 10);
    assert_eq!(collector.Samples.len(), 3);
    assert!(collector.FMSketch.NDV() >= 1);
    let proto = SampleCollectorToProto(&collector);
    let decoded = SampleCollectorFromProto(&proto);
    assert_eq!(decoded.Count, collector.Count);
    assert_eq!(decoded.NullCount, collector.NullCount);
    assert_eq!(decoded.FMSketch.NDV(), collector.FMSketch.NDV());
    assert_eq!(decoded.TotalSize, collector.TotalSize);
    assert_eq!(decoded.Samples.len(), collector.Samples.len());
    assert!(!proto.has_cm_sketch());
    assert!(decoded.TopN.is_none());
}

/// 加权蓄水池应保留权重最高的若干行，且 Base 可与 FromProto 对齐。
#[test]
fn row_reservoir_keeps_largest_weights() {
    let mut collector = NewReservoirRowSampleCollector(2, 1, 128);
    collector.SampleRow(vec![types::NewIntDatum(1)], 1);
    collector.SampleRow(vec![types::NewIntDatum(2)], 5);
    collector.SampleRow(vec![types::NewIntDatum(3)], 3);
    let weights = collector
        .Base()
        .Samples
        .iter()
        .map(|sample| sample.Weight)
        .collect::<Vec<_>>();
    assert_eq!(weights, vec![3, 5]);
    let proto = collector.Base().ToProto();
    let decoded = baseCollector::FromProto(&proto);
    assert_eq!(decoded.Samples.len(), 2);
}

// Go TestWeightedSampling.
/// 对应 Go TestWeightedSampling：全局最高优先级权重应保留在样本中。
#[test]
fn weighted_sampling_keeps_highest_priority_rows() {
    let mut collector = NewReservoirRowSampleCollector(3, 1, 128);
    for weight in [8, 2, 9, 1, 7, 3] {
        collector.SampleRow(vec![types::NewIntDatum(weight)], weight);
    }
    assert_eq!(
        collector
            .Base()
            .Samples
            .iter()
            .map(|sample| sample.Weight)
            .collect::<Vec<_>>(),
        vec![7, 8, 9]
    );
}

// Go TestDistributedWeightedSampling.
/// 对应 Go TestDistributedWeightedSampling：两路合并后应等于全局 Top 权重。
#[test]
fn distributed_weighted_sampling_merge_matches_global_top_weights() {
    let mut left = NewReservoirRowSampleCollector(2, 1, 128);
    let mut right = NewReservoirRowSampleCollector(2, 1, 128);
    left.SampleRow(vec![types::NewIntDatum(1)], 1);
    left.SampleRow(vec![types::NewIntDatum(8)], 8);
    right.SampleRow(vec![types::NewIntDatum(4)], 4);
    right.SampleRow(vec![types::NewIntDatum(9)], 9);
    left.MergeCollector(&right);
    assert_eq!(
        left.Base()
            .Samples
            .iter()
            .map(|sample| sample.Weight)
            .collect::<Vec<_>>(),
        vec![8, 9]
    );
}

// Go TestBuildStatsOnRowSample.
/// 对应 Go TestBuildStatsOnRowSample：行采样构建应跟踪列与列组 FM Sketch。
#[test]
fn build_stats_on_row_sample_tracks_columns_and_groups() {
    let context = stmtctx::NewStmtCtx();
    let builder = RowSampleBuilder {
        ColGroups: vec![vec![0, 1]],
        MaxSampleSize: 4,
        SampleRate: 0.0,
        MaxFMSketchSize: 128,
    };
    let rows = (0..8)
        .map(|value| vec![types::NewIntDatum(value), types::NewIntDatum(value % 2)])
        .collect();
    let collector = builder.Collect(&context, rows).unwrap().unwrap();
    let base = match collector {
        RowSampleCollectorKind::Reservoir(value) => value.baseCollector,
        RowSampleCollectorKind::Bernoulli(value) => value.baseCollector,
    };
    assert_eq!(base.Count, 8);
    assert_eq!(base.FMSketches.len(), 3);
    assert_eq!(base.Samples.len(), 4);
}

// Go TestBuildSampleFullNDV.
/// 对应 Go TestBuildSampleFullNDV：样本未截断时 FM Sketch NDV 等于不同值个数。
#[test]
fn full_sample_ndv_equals_distinct_input() {
    let context = stmtctx::NewStmtCtx();
    let mut collector = SampleCollector::New(10, 128);
    for value in 0..10 {
        collector
            .Collect(&context, types::NewIntDatum(value))
            .unwrap();
    }
    assert_eq!(collector.Samples.len(), 10);
    assert_eq!(collector.FMSketch.NDV(), 10);
}

// Go TestSampleSerial.
/// 对应 Go TestSampleSerial：序列化应保留空值计数、非空计数与样本字节。
#[test]
fn sample_serial_preserves_null_count_size_and_values() {
    let context = stmtctx::NewStmtCtx();
    let mut collector = SampleCollector::New(4, 128);
    collector
        .Collect(&context, types::Datum::default())
        .unwrap();
    collector
        .Collect(&context, types::NewBytesDatum(vec![1, 2]))
        .unwrap();
    let decoded = SampleCollectorFromProto(&SampleCollectorToProto(&collector));
    assert_eq!(decoded.NullCount, 1);
    assert_eq!(decoded.Count, 1);
    assert_eq!(decoded.Samples[0].Value.GetBytes(), vec![1, 2]);
}

fn sample_items(values: impl IntoIterator<Item = types::Datum>) -> Vec<SampleItem> {
    values
        .into_iter()
        .enumerate()
        .map(|(ordinal, value)| SampleItem {
            Value: value,
            Handle: 0,
            Ordinal: ordinal as i32,
        })
        .collect()
}

#[test]
fn TestSampleSerial_sort_sample_items_keeps_error_after_successful_comparisons() {
    let decimal = |value| {
        let mut decimal = types::MyDecimal::default();
        decimal.FromInt(value);
        types::NewDecimalDatum(decimal)
    };
    let mut items = sample_items([
        types::NewStringDatum("abc".to_owned()),
        decimal(1),
        decimal(2),
        decimal(3),
    ]);

    assert!(sortSampleItems(&mut items).is_err());
}

#[test]
fn TestSampleSerial_sort_sample_items_keeps_first_of_distinct_errors() {
    let mut items = sample_items([
        types::NewDecimalDatum(types::MyDecimal::default()),
        types::NewStringDatum("abc".to_owned()),
        types::NewStringDatum("1x".to_owned()),
    ]);
    let comparison_error = |index: usize| {
        items[index]
            .Value
            .Compare(
                (*types::DefaultStmtNoWarningContext).clone(),
                &items[0].Value,
                collate::GetBinaryCollator().as_ref(),
            )
            .unwrap_err()
            .to_string()
    };
    let first = comparison_error(1);
    assert_ne!(first, comparison_error(2));

    // "1x" sorts before "abc", so insertion also compares it with the decimal.
    assert_eq!(sortSampleItems(&mut items).unwrap_err().to_string(), first);
}

// Go SampleCollector.Destroy and SampleCollectorFromProto.
/// Lifecycle and decoded transient state must match Go: sketches are cleared and reservoir state is not synthesized.
#[test]
fn destroy_and_proto_restore_reset_transient_collector_state() {
    let context = stmtctx::NewStmtCtx();
    let mut collector = SampleCollector::New(2, 128);
    collector.Collect(&context, types::NewIntDatum(1)).unwrap();
    collector.Destroy();
    assert_eq!(collector.FMSketch.NDV(), 0);

    let mut proto = tipb::SampleCollector::new();
    proto.set_samples(protobuf::RepeatedField::from_vec(vec![vec![1], vec![2]]));
    let decoded = SampleCollectorFromProto(&proto);
    assert_eq!(decoded.MaxSampleSize, 0);
    assert!(decoded.Samples.iter().all(|sample| sample.Ordinal == 0));
}

#[test]
fn histogram_uses_active_defaults() {
    struct Restore(u64, u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            vardef::AnalyzeDefaultNumBuckets.Store(self.0);
            vardef::AnalyzeDefaultNumTopN.Store(self.1);
        }
    }
    let _restore = Restore(
        vardef::AnalyzeDefaultNumBuckets.Load(),
        vardef::AnalyzeDefaultNumTopN.Load(),
    );
    vardef::AnalyzeDefaultNumBuckets.Store(4);
    vardef::AnalyzeDefaultNumTopN.Store(4);
    let ctx = stmtctx::NewStmtCtx();
    let mut collector = crate::SampleCollector::New(1000, 35);
    for (value, count) in [(1, 20), (2, 3), (3, 3), (4, 3), (5, 3), (6, 3)] {
        for _ in 0..count {
            collector.Collect(&ctx, types::NewIntDatum(value)).unwrap();
        }
    }
    let tp = types::NewFieldType(types::mysql::TypeLonglong);
    let (hist, top) =
        crate::BuildHistAndTopN(&ctx, 4, 4, 1, &mut collector.clone(), &tp, true).unwrap();
    assert_eq!(top.Num(), 1);
    assert_eq!(hist.Len(), 2);
    let (_, explicit) =
        crate::BuildHistAndTopN(&ctx, 4, 5, 1, &mut collector.clone(), &tp, true).unwrap();
    assert_eq!(explicit.Num(), 5);
    let (explicit, top) =
        crate::BuildHistAndTopN(&ctx, 5, 4, 1, &mut collector, &tp, true).unwrap();
    assert_eq!(top.Num(), 1);
    assert!(explicit.Len() > hist.Len());
}

#[test]
fn sample_proto_reads_only_top_n_from_legacy_cm_sketch() {
    let mut top = NewTopN(1);
    top.AppendTopN(b"hot".to_vec(), 9);
    let mut proto = tipb::SampleCollector::new();
    let mut legacy = CMSketchToProto(None, Some(&top));
    // An empty counter row would be invalid for a CMS decoder.
    legacy.mut_rows().push(tipb::CmSketchRow::new());
    proto.set_cm_sketch(legacy);
    let decoded = SampleCollectorFromProto(&proto);
    assert_eq!(decoded.TopN.as_ref().unwrap().QueryTopN(b"hot"), (9, true));
    assert!(!SampleCollectorToProto(&decoded).has_cm_sketch());
}

#[test]
fn collect_and_merge_columns_preserves_fm_ndv_counts_and_sample_limit() {
    let context = stmtctx::NewStmtCtx();
    let builder = SampleBuilder {
        MaxSampleSize: 2,
        MaxFMSketchSize: 128,
    };
    let rows = vec![
        vec![types::NewIntDatum(1), types::NewIntDatum(2)],
        vec![types::NewIntDatum(2), types::Datum::default()],
        vec![types::NewIntDatum(3), types::NewIntDatum(4)],
    ];
    let mut collectors = builder.CollectColumnStats(&context, rows).unwrap();
    assert_eq!(collectors.len(), 2);
    let right = collectors.pop().unwrap();
    let left = &mut collectors[0];
    assert_eq!(left.FMSketch.NDV(), 3);
    left.IsMerger = true;
    left.MergeSampleCollector(&context, &right).unwrap();
    assert_eq!((left.Count, left.NullCount), (5, 1));
    assert_eq!(left.FMSketch.NDV(), 4);
    assert_eq!(left.Samples.len(), 2);
    assert!(!SampleCollectorToProto(left).has_cm_sketch());
}
