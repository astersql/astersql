// Copyright 2026 AsterSQL.

use super::*;

#[test]
fn go_merge_49_adaptive_purge_respects_rate_budget_and_batch_limit() {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(100);
    let plan = MLogPurgeThrottlePlan::new(100_000, deadline, 2_000.0, 0.5)
        .expect("positive pending rows and deadline");
    assert!(plan.target_rate >= 2_000.0);
    assert_eq!(plan.batch_size(10_000), 8_000);
    assert_eq!(plan.batch_size(500), 500);
    assert!(MLogPurgeThrottlePlan::new(0, deadline, 2_000.0, 0.5).is_none());
    assert!(MLogPurgeThrottlePlan::new(100, deadline, 2_000.0, 0.0).is_none());
}

#[test]
fn go_merge_49_adaptive_purge_splits_linear_and_sharded_row_ids() {
    let linear = MLogPendingRowStats {
        pending_rows: 16_000,
        row_id_bounds: Some((0, 15_999)),
    };
    assert_eq!(
        mlog_purge_row_id_ranges(&linear, 0),
        vec![
            MLogRowIDRange {
                start: 0,
                end: 7_999
            },
            MLogRowIDRange {
                start: 8_000,
                end: 15_999
            },
        ]
    );
    let sharded = MLogPendingRowStats {
        pending_rows: 16_000,
        row_id_bounds: Some((0, i64::MAX)),
    };
    assert_eq!(
        mlog_purge_row_id_ranges(&sharded, 1),
        vec![
            MLogRowIDRange {
                start: 0,
                end: (1_i64 << 62) - 1
            },
            MLogRowIDRange {
                start: 1_i64 << 62,
                end: i64::MAX
            },
        ]
    );
}

#[test]
fn mlog_purge_row_id_and_commit_ts_bounds() {
    let f = crate::runtime::normal_ddl_fixture::Fixture::new();
    let log_id = f.table + 8000;
    let key = |id| {
        kv::Key(
            astersql_tablecodec::EncodeRowKeyWithHandle(
                log_id,
                Box::new(astersql_tablecodec::kv::IntHandle(id)),
            )
            .0,
        )
    };
    f.domain.storage().with_storage(|store| {
        let ctx = kv::Context::default();
        let insert = |ids: &[i64]| {
            let mut txn = store.Begin(&[]).unwrap();
            for &id in ids {
                txn.Set(key(id), vec![1]).unwrap();
            }
            txn.Commit(&ctx).unwrap();
            store
                .GetSnapshot(store.CurrentVersion("global").unwrap())
                .Get(&ctx, key(ids[0]), &[])
                .unwrap()
                .CommitTs
        };
        let lower = insert(&[11]);
        insert(&[9, 10, 21]);
        let upper = insert(&[20]);
        insert(&[19]);
        let mut txn = store.Begin(&[]).unwrap();
        let (deleted, _, exhausted) = purge_mlog_snapshot_batch_from(
            txn.as_mut(),
            log_id,
            Some(lower),
            upper,
            16,
            None,
            Some(MLogRowIDRange { start: 10, end: 20 }),
        )
        .unwrap();
        assert_eq!(deleted, 2);
        assert!(exhausted);
        txn.Commit(&ctx).unwrap();
        let snapshot = store.GetSnapshot(store.CurrentVersion("global").unwrap());
        for id in [9, 11, 19, 21] {
            assert_eq!(
                snapshot.Get(&ctx, key(id), &[]).unwrap().Value,
                vec![1],
                "row {id}"
            );
        }
        for id in [10, 20] {
            assert!(snapshot.Get(&ctx, key(id), &[]).is_err(), "row {id}");
        }
    });
}
