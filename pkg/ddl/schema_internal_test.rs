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

//! Recovery GC protection and label ownership regressions.
#![allow(non_snake_case)]
use crate::table::RecoverGCBarrier;
use astersql_ddl_label as label;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

#[test]
fn TestBuildTableLabelRuleOwnership() {
    let codec = label::tikv::NewCodecV1();
    let id = label::NewRuleID(codec.clone(), "db".into(), "t".into(), String::new());
    let mut rule = label::Rule::default();
    rule.Labels.push(label::pd::RegionLabel {
        Key: "a".into(),
        Value: "table".into(),
        ..Default::default()
    });
    rule.Reset(
        codec.clone(),
        "old_db".into(),
        "old_t".into(),
        String::new(),
        vec![100],
    );
    let before = rule.String();
    let ids = vec![30, 10, 20];
    let rules = std::collections::HashMap::from([(id.clone(), rule)]);
    let build = |rules: &std::collections::HashMap<String, label::Rule>| {
        crate::partition::build_table_label_rule(codec.clone(), "db", "t", &ids, rules)
    };
    assert_eq!(build(&rules).unwrap().ID, id);
    assert_eq!(rules[&id].String(), before);
    assert_eq!(ids, [30, 10, 20]);
    assert!(build(&Default::default()).is_none());
}

struct Pd {
    calls: mpsc::Sender<(u32, String, Option<u64>)>,
    fail_after: usize,
    count: Mutex<usize>,
}
impl astersql_kv::RecoverGCClient for Pd {
    fn update(
        &self,
        keyspace: u32,
        id: &str,
        lease: Option<(u64, Duration)>,
        _: &astersql_kv::Context,
    ) -> Result<(), String> {
        if let Some((_, ttl)) = lease {
            assert_eq!(ttl, Duration::from_secs(3600));
            let mut count = self.count.lock().unwrap();
            *count += 1;
            if *count > self.fail_after {
                return Err("renew failed".into());
            }
        }
        self.calls
            .send((keyspace, id.to_owned(), lease.map(|v| v.0)))
            .unwrap();
        Ok(())
    }
}

fn client(
    limit: usize,
) -> (
    Arc<dyn astersql_kv::RecoverGCClient>,
    mpsc::Receiver<(u32, String, Option<u64>)>,
) {
    let (calls, rx) = mpsc::channel();
    (
        Arc::new(Pd {
            calls,
            fail_after: limit,
            count: Mutex::new(0),
        }),
        rx,
    )
}
const WAIT: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(15);

#[test]
fn TestRecoverGCBarrierUsesActualKeyspaceAndRenews() {
    let (pd, rx) = client(usize::MAX);
    let mut guard = RecoverGCBarrier::new(Some((42, pd)), 1001);
    guard.set(100).unwrap();
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap(),
        (42, "ddl-recover-42-1001".into(), Some(100))
    );
    guard.start_renewing(150, TICK).unwrap();
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap(),
        (42, "ddl-recover-42-1001".into(), Some(150))
    );
    guard.finish().unwrap();
    assert_eq!(
        rx.into_iter().last().unwrap(),
        (42, "ddl-recover-42-1001".into(), None)
    );
}

#[test]
fn TestRecoverSchemaRenewsGCBarrierWhilePreparationBlocked() {
    for fails in [false, true] {
        let (pd, rx) = client(if fails { 1 } else { usize::MAX });
        let mut guard = RecoverGCBarrier::new(Some((42, pd)), 1001);
        guard.interval = TICK;
        let mut cancelled = false;
        let mut removed = Vec::new();
        let result = crate::job_worker::run_recover_job(
            guard,
            100,
            || cancelled = true,
            |e| e,
            |barrier| {
                assert_eq!(rx.recv_timeout(WAIT).unwrap().2, Some(100));
                // Simulate ListTables blocked on a snapshot. It can return an
                // unrelated error when the renewer cancels the read.
                if fails {
                    let start = std::time::Instant::now();
                    while !barrier.context().is_cancelled() && start.elapsed() < WAIT {
                        std::thread::sleep(TICK);
                    }
                    assert!(barrier.context().is_cancelled());
                    return Err("snapshot cancelled".into());
                }
                assert_eq!(rx.recv_timeout(WAIT).unwrap().2, Some(100));
                barrier.check()?;
                crate::schema::remove_recover_schema_gc_delete_range(777, &[], |id| {
                    removed.push(id);
                    Ok(())
                })
            },
        );
        assert_eq!(cancelled, fails);
        assert_eq!(
            result,
            if fails {
                Err("renew failed".into())
            } else {
                Ok(())
            }
        );
        assert_eq!(removed.is_empty(), fails);
        assert_eq!(rx.into_iter().last().unwrap().2, None);
    }
}

#[test]
fn TestRecoverSchemaRemovesGCDeleteRangeOnce() {
    for (schema, ids, expected) in [
        (777, vec![777, 777, 777, 888], vec![777]),
        (0, vec![777, 777, 777], vec![777]),
        (0, vec![0, 777, 888, 777], vec![777, 888]),
        (0, vec![], vec![]),
    ] {
        let mut statements = Vec::new();
        let mut rollback = false;
        crate::schema::remove_recover_schema_gc_delete_range(schema, &ids, |id| {
            crate::delete_range::remove_from_gc_delete_range_with_session(
                id,
                &mut rollback,
                |sql| {
                    statements.push(sql.to_owned());
                    Ok(())
                },
            )
        })
        .unwrap();
        assert_eq!(rollback, !expected.is_empty());
        assert_eq!(
            statements,
            expected
                .iter()
                .map(|id| format!("DELETE FROM mysql.gc_delete_range WHERE job_id = {id}"))
                .collect::<Vec<_>>()
        );
    }
    let mut rollback = false;
    assert!(
        crate::delete_range::remove_from_gc_delete_range_with_session(777, &mut rollback, |_| Err(
            "delete failed".into()
        ))
        .is_err()
    );
    assert!(rollback);
}

#[test]
fn TestRecoverGCBarrierUsesActualKeyspaceAndRenews_compatibility() {
    struct Unsupported;
    impl astersql_kv::RecoverGCClient for Unsupported {
        fn update(
            &self,
            _: u32,
            _: &str,
            _: Option<(u64, Duration)>,
            _: &astersql_kv::Context,
        ) -> Result<(), String> {
            Err("rpc error: code = Unimplemented".into())
        }
    }
    for pd in [
        None,
        Some((
            42,
            Arc::new(Unsupported) as Arc<dyn astersql_kv::RecoverGCClient>,
        )),
    ] {
        let should_fail = pd.is_some() && astersql_config_kerneltype::IsNextGen();
        let mut cancelled = false;
        let mut prepared = false;
        let result = crate::job_worker::run_recover_job(
            RecoverGCBarrier::new(pd, 1001),
            100,
            || cancelled = true,
            |e| e,
            |_| {
                prepared = true;
                Ok(())
            },
        );
        assert_eq!(result.is_err(), should_fail);
        assert_eq!(cancelled, should_fail);
        assert_eq!(prepared, !should_fail);
    }
}

#[test]
fn TestRecoverSchemaRemovesGCDeleteRangeOnce_pending_only() {
    use crate::delete_range::{DeleteRangeManager, DeleteRangeTask};
    let task = |job_id| DeleteRangeTask {
        job_id,
        ..Default::default()
    };
    let mut manager = DeleteRangeManager {
        pending: vec![task(777), task(888), task(777)],
        completed: vec![task(777)],
        ..Default::default()
    };
    manager.remove_from_gc_delete_range(777);
    assert_eq!(manager.pending, vec![task(888)]);
    assert_eq!(manager.completed, vec![task(777)]);
}
