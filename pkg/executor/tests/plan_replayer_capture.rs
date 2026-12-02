// Copyright 2026 AsterSQL.

#[test]
fn test_remove_capture_task_commit_40a24ee() {
    use astersql_domain::plan_replayer::PlanReplayerTaskCollector;
    use astersql_domain::plan_replayer::PlanReplayerTaskKey;
    use astersql_domain::plan_replayer::PlanReplayerTaskSource;
    use astersql_executor::plan_replayer::{PlanReplayerCaptureInfo, execute_capture_task};
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    #[derive(Default)]
    struct TaskSource {
        tasks: RefCell<BTreeSet<(String, String)>>,
    }

    impl PlanReplayerTaskSource for TaskSource {
        fn execute_internal(
            &self,
            context: &astersql_kv::Context,
            sql: &str,
            args: &[&str],
        ) -> Result<Vec<Vec<String>>, String> {
            assert_eq!(
                astersql_kv::GetInternalSourceType(context),
                astersql_kv::InternalTxnStatsForegroundPriority,
            );
            if sql == "select sql_digest, plan_digest from mysql.plan_replayer_task" {
                assert!(args.is_empty());
                return Ok(self
                    .tasks
                    .borrow()
                    .iter()
                    .map(|(sql, plan)| vec![sql.clone(), plan.clone()])
                    .collect());
            }

            let [sql_digest, plan_digest] = args else {
                panic!("expected two bound digests");
            };
            let key = (sql_digest.to_string(), plan_digest.to_string());
            match sql {
                "select * from mysql.plan_replayer_task where sql_digest = %? and plan_digest = %?" => {
                    if self.tasks.borrow().contains(&key) {
                        return Ok(vec![vec![key.0, key.1]]);
                    }
                }
                "insert into mysql.plan_replayer_task (sql_digest, plan_digest) values (%?,%?)" => {
                    assert!(self.tasks.borrow_mut().insert(key));
                }
                "delete from mysql.plan_replayer_task where sql_digest = %? and plan_digest = %?" =>
                {
                    self.tasks.borrow_mut().remove(&key);
                }
                "select * from mysql.plan_replayer_status where sql_digest = %? and plan_digest = %? and fail_reason is null" =>
                    {}
                _ => panic!("unexpected SQL: {sql}"),
            }
            Ok(Vec::new())
        }
    }

    let source = TaskSource::default();
    let collector = PlanReplayerTaskCollector::default();
    let mut capture = PlanReplayerCaptureInfo {
        sql_digest: "a1".into(),
        plan_digest: "*".into(),
        remove: false,
    };
    execute_capture_task(&source, &collector, &capture).unwrap();
    assert_eq!(
        execute_capture_task(&source, &collector, &capture),
        Err("plan replayer capture task already exists".into()),
    );
    execute_capture_task(
        &source,
        &collector,
        &PlanReplayerCaptureInfo {
            plan_digest: "b2".into(),
            ..capture.clone()
        },
    )
    .unwrap();
    capture.remove = true;
    execute_capture_task(&source, &collector, &capture).unwrap();
    assert_eq!(
        collector.tasks(),
        [PlanReplayerTaskKey {
            sql_digest: "a1".into(),
            plan_digest: "b2".into(),
        }]
    );
}
