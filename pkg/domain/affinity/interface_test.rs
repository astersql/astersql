// Copyright 2026 AsterSQL.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use astersql_domain_affinity::interface::{
    create_groups_if_not_exists, delete_groups, delete_groups_with_retry, get_group_states,
    get_groups, init_manager,
};
use astersql_domain_affinity::manager::{
    AffinityError, AffinityGroupKeyRange, AffinityGroupState, Context, PdClient,
};

pub(crate) static PACKAGE_STATE_TEST_LOCK: Mutex<()> = Mutex::new(());
static LOG_RECORDS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static INSTALL_LOGGER: Once = Once::new();

struct RecordingLogger;

impl log::Log for RecordingLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Error
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            LOG_RECORDS
                .lock()
                .unwrap()
                .push((record.target().to_owned(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

static RECORDING_LOGGER: RecordingLogger = RecordingLogger;

pub(crate) fn lock_package_state() -> MutexGuard<'static, ()> {
    PACKAGE_STATE_TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn reset_log_records() {
    INSTALL_LOGGER.call_once(|| {
        log::set_logger(&RECORDING_LOGGER).expect("test logger must install once");
        log::set_max_level(log::LevelFilter::Error);
    });
    LOG_RECORDS.lock().unwrap().clear();
}

struct TestContext {
    cancelled: bool,
    deadline: Option<Instant>,
}

impl Context for TestContext {
    fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
}

#[derive(Default)]
struct ContextRecordingClient {
    observations: Mutex<Vec<(&'static str, bool, Option<Instant>)>>,
}

impl ContextRecordingClient {
    fn record(&self, operation: &'static str, ctx: &dyn Context) {
        self.observations
            .lock()
            .unwrap()
            .push((operation, ctx.is_cancelled(), ctx.deadline()));
    }
}

impl PdClient for ContextRecordingClient {
    fn create_affinity_groups(
        &self,
        ctx: &dyn Context,
        groups: &HashMap<String, Vec<AffinityGroupKeyRange>>,
        _skip_exist_check: bool,
    ) -> Result<HashMap<String, AffinityGroupState>, AffinityError> {
        self.record("create", ctx);
        Ok(groups
            .keys()
            .map(|id| (id.clone(), AffinityGroupState::new(id, 1)))
            .collect())
    }

    fn batch_delete_affinity_groups(
        &self,
        ctx: &dyn Context,
        _ids: &[String],
        _force: bool,
    ) -> Result<(), AffinityError> {
        self.record("delete", ctx);
        Ok(())
    }

    fn get_affinity_groups(
        &self,
        ctx: &dyn Context,
        _ids: &[String],
    ) -> Result<HashMap<String, AffinityGroupState>, AffinityError> {
        self.record("get", ctx);
        Ok(HashMap::new())
    }

    fn get_all_affinity_groups(
        &self,
        ctx: &dyn Context,
    ) -> Result<HashMap<String, AffinityGroupState>, AffinityError> {
        self.record("get_all", ctx);
        Ok(HashMap::new())
    }
}

#[derive(Default)]
struct AlwaysFailDeleteClient {
    delete_calls: AtomicUsize,
}

impl PdClient for AlwaysFailDeleteClient {
    fn create_affinity_groups(
        &self,
        _ctx: &dyn Context,
        _groups: &HashMap<String, Vec<AffinityGroupKeyRange>>,
        _skip_exist_check: bool,
    ) -> Result<HashMap<String, AffinityGroupState>, AffinityError> {
        Ok(HashMap::new())
    }

    fn batch_delete_affinity_groups(
        &self,
        _ctx: &dyn Context,
        _ids: &[String],
        _force: bool,
    ) -> Result<(), AffinityError> {
        let attempt = self.delete_calls.fetch_add(1, Ordering::SeqCst) + 1;
        Err(AffinityError::new(format!("attempt-{attempt}")))
    }

    fn get_affinity_groups(
        &self,
        _ctx: &dyn Context,
        _ids: &[String],
    ) -> Result<HashMap<String, AffinityGroupState>, AffinityError> {
        Ok(HashMap::new())
    }

    fn get_all_affinity_groups(
        &self,
        _ctx: &dyn Context,
    ) -> Result<HashMap<String, AffinityGroupState>, AffinityError> {
        Ok(HashMap::new())
    }
}

#[test]
fn package_api_forwards_context_to_every_pd_operation() {
    let _guard = lock_package_state();
    let client = Arc::new(ContextRecordingClient::default());
    init_manager(Some(client.clone()));
    let deadline = Instant::now() + Duration::from_secs(30);
    let ctx = TestContext {
        cancelled: true,
        deadline: Some(deadline),
    };
    let groups = HashMap::from([(
        "g1".to_owned(),
        vec![AffinityGroupKeyRange::new(b"a", b"b")],
    )]);
    let ids = vec!["g1".to_owned()];

    assert!(create_groups_if_not_exists(&ctx, &groups).is_err());
    create_groups_if_not_exists(
        &TestContext {
            cancelled: false,
            deadline: Some(deadline),
        },
        &groups,
    )
    .unwrap();
    delete_groups(&ctx, &ids).unwrap();
    get_groups(&ctx, &ids).unwrap();
    get_group_states(&ctx, &ids).unwrap();

    assert_eq!(
        *client.observations.lock().unwrap(),
        vec![
            ("create", false, Some(deadline)),
            ("delete", true, Some(deadline)),
            ("get", true, Some(deadline)),
            ("get", true, Some(deadline)),
        ]
    );
    let observations = client.observations.lock().unwrap().len();
    get_group_states(&ctx, &[]).unwrap();
    assert_eq!(observations, client.observations.lock().unwrap().len());
    init_manager(None);
}

#[test]
fn final_delete_failure_is_logged_once_with_error_and_group_ids() {
    let _guard = lock_package_state();
    reset_log_records();
    let client = Arc::new(AlwaysFailDeleteClient::default());
    init_manager(Some(client.clone()));
    let ids = vec!["g1".to_owned(), "g2".to_owned()];

    let error = delete_groups_with_retry(
        &TestContext {
            cancelled: false,
            deadline: None,
        },
        &ids,
    )
    .unwrap_err();

    init_manager(None);
    assert_eq!(error.to_string(), "attempt-4");
    assert_eq!(client.delete_calls.load(Ordering::SeqCst), 4);
    let records = LOG_RECORDS.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, "astersql_domain_affinity");
    assert!(
        records[0]
            .1
            .contains("Failed to delete affinity groups after retries")
    );
    assert!(records[0].1.contains("error=attempt-4"));
    assert!(records[0].1.contains("groupIDs=[\"g1\", \"g2\"]"));
}

#[test]
fn test_delete_groups_with_retry_commit_896fc42() {
    let _guard = lock_package_state();
    let client = Arc::new(AlwaysFailDeleteClient::default());
    init_manager(Some(client.clone()));
    let ids = ["replacement".to_owned()];
    let cancelled = TestContext {
        cancelled: true,
        deadline: None,
    };
    delete_groups_with_retry(&cancelled, &[]).unwrap();
    assert_eq!(
        delete_groups_with_retry(&cancelled, &ids)
            .unwrap_err()
            .to_string(),
        "context cancelled"
    );
    assert_eq!(client.delete_calls.load(Ordering::SeqCst), 0);
    let expiring = TestContext {
        cancelled: false,
        deadline: Some(Instant::now() + Duration::from_millis(30)),
    };
    assert_eq!(
        delete_groups_with_retry(&expiring, &ids)
            .unwrap_err()
            .to_string(),
        "context deadline exceeded"
    );
    assert_eq!(client.delete_calls.load(Ordering::SeqCst), 1);
    init_manager(None);
}

#[test]
fn affinity_create_retry_transient_only() {
    use crate::{BackgroundContext, retry_create};
    for (code, expected) in [(400, 1), (409, 1), (429, 1), (503, 4), (0, 4)] {
        let mut calls = 0;
        let err = retry_create(&BackgroundContext, || {
            calls += 1;
            Err(if code == 0 {
                AffinityError::new("connection reset")
            } else {
                AffinityError::http_status(code, "failure")
            })
        })
        .unwrap_err();
        assert_eq!(calls, expected);
        assert_eq!(err.status_code(), (code != 0).then_some(code));
    }
    let mut calls = 0;
    retry_create(&BackgroundContext, || {
        calls += 1;
        if calls == 1 {
            Err(AffinityError::http_status(503, "unavailable"))
        } else {
            Ok(())
        }
    })
    .unwrap();
    assert_eq!(calls, 2);
}

#[test]
fn affinity_retry_cancellation_wins_over_request_failure() {
    use std::sync::atomic::AtomicBool;
    struct Cancel(AtomicBool);
    impl Context for Cancel {
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
        fn deadline(&self) -> Option<Instant> {
            None
        }
    }
    for before in [false, true] {
        for delete in [false, true] {
            let ctx = Cancel(AtomicBool::new(before));
            let calls = AtomicUsize::new(0);
            let op = || {
                calls.fetch_add(1, Ordering::SeqCst);
                ctx.0.store(true, Ordering::SeqCst);
                Err(AffinityError::http_status(400, "bad request"))
            };
            let error = if delete {
                crate::retry_delete(&ctx, &["g".into()], op)
            } else {
                crate::retry_create(&ctx, op)
            }
            .unwrap_err();
            assert_eq!(error.to_string(), "context cancelled");
            assert_eq!(calls.load(Ordering::SeqCst), if before { 0 } else { 1 });
        }
    }
}
