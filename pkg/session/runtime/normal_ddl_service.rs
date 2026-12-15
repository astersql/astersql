// Copyright 2026 AsterSQL.

//! Normal Domain DDL lifecycle. Cross-keyspace factories never instantiate this service.
use super::system_session::SystemSessionPool;
use astersql_ddl::job_scheduler::JobScheduler;
use astersql_ddl::job_worker::{DurableJobExecutor, JobLease, JobWorker, WorkerType};
use astersql_domain::domain::{DdlService, StartMode};
use astersql_owner::manager::{Context, Manager};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const STORAGE_CLASS_TRANSITION_POLL_INTERVAL: Duration = Duration::from_secs(10);
const STORAGE_CLASS_TRANSITION_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
// Match Go's dispatchLoopWaitingDuration. Dependency builds do not inherit
// `cfg(test)`, so integration tests need a scoped override.
static DDL_DISPATCH_LOOP_WAITING_MILLIS: AtomicU64 = AtomicU64::new(1_000);
static DDL_DISPATCH_LOOP_WAITING_OVERRIDE: Mutex<()> = Mutex::new(());

pub(super) fn ddl_dispatch_loop_waiting_duration() -> Duration {
    Duration::from_millis(DDL_DISPATCH_LOOP_WAITING_MILLIS.load(Ordering::Relaxed))
}

/// Restores the production DDL scheduler polling interval when dropped.
pub struct DdlDispatchLoopWaitingIntervalGuard {
    previous_millis: u64,
    _override: MutexGuard<'static, ()>,
}

impl Drop for DdlDispatchLoopWaitingIntervalGuard {
    fn drop(&mut self) {
        DDL_DISPATCH_LOOP_WAITING_MILLIS.store(self.previous_millis, Ordering::Relaxed);
    }
}

/// Applies a short integration-test cadence without bypassing durable DDL.
pub fn reduce_ddl_dispatch_loop_waiting_interval_for_test() -> DdlDispatchLoopWaitingIntervalGuard {
    let override_guard = DDL_DISPATCH_LOOP_WAITING_OVERRIDE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous_millis = DDL_DISPATCH_LOOP_WAITING_MILLIS.swap(1, Ordering::Relaxed);
    DdlDispatchLoopWaitingIntervalGuard {
        previous_millis,
        _override: override_guard,
    }
}

fn parse_transition_time(value: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f")
        .map(|value| value.and_utc())
        .map_err(|error| error.to_string())
}

fn transition_statuses(
    pool: &SystemSessionPool,
) -> Result<Vec<astersql_ddl::storage_class_transition::StorageClassTransitionStatus>, String> {
    let rows = pool.acquire()?.query(
        "SELECT table_schema,table_name,table_id,COALESCE(partition_name,''),COALESCE(partition_id,0),direction,schema_version,start_ts,start_time,physical_targets FROM mysql.tidb_storage_class_transition_history WHERE state='RUNNING' ORDER BY start_ts,table_id,direction",
    )?;
    let now = chrono::Utc::now();
    rows.into_iter()
        .map(|row| {
            if row.len() != 10 {
                return Err("invalid storage class transition status row".into());
            }
            let start_ts = row[7].parse::<u64>().map_err(|error| error.to_string())?;
            let start_time = astersql_meta_model::TSConvert2Time(start_ts);
            let targets =
                serde_json::from_str::<Vec<_>>(&row[9]).map_err(|error| error.to_string())?;
            let mut operation =
                astersql_ddl::storage_class_transition::StorageClassTransitionOperation {
                    status: astersql_ddl::storage_class_transition::StorageClassTransitionStatus {
                        table_schema: row[0].clone(),
                        table_name: row[1].clone(),
                        table_id: row[2].parse::<i64>().map_err(|error| error.to_string())?,
                        partition_name: row[3].clone(),
                        partition_id: row[4].parse::<i64>().map_err(|error| error.to_string())?,
                        direction: row[5].clone(),
                        total_replicas: 0,
                        completed_replicas: 0,
                        progress: 0.0,
                        progress_valid: false,
                        start_time,
                        duration: now
                            .signed_duration_since(start_time)
                            .max(chrono::Duration::zero()),
                        last_update_time: None,
                        status_valid: false,
                        physical_table_ids: Vec::new(),
                        schema_version: row[6].parse::<i64>().map_err(|error| error.to_string())?,
                        start_ts,
                    },
                    target: astersql_ddl::storage_class_transition::target_for_direction(&row[5])?
                        .to_owned(),
                    targets,
                };
            astersql_ddl::storage_class_transition::set_targets(&mut operation);
            if let Some(observed) = pool
                .storage_class_transition_manager()
                .cached_observation(&operation)
            {
                operation.status = observed;
                operation.status.duration = now
                    .signed_duration_since(start_time)
                    .max(chrono::Duration::zero());
            }
            Ok(operation.status)
        })
        .collect()
}

fn poll_storage_class_transitions(pool: &SystemSessionPool) -> Result<(), String> {
    if !astersql_config_kerneltype::IsNextGen() {
        return Ok(());
    }
    let (_, stores) =
        astersql_domain_infosync::GetTiFlashProgressStores().map_err(|error| error.to_string())?;
    let keyspace_id =
        astersql_domain_infosync::GetTiKVStatusKeyspaceID().map_err(|error| error.to_string())?;
    let session = pool.acquire()?;
    let rows = session.query("SELECT table_id,direction,start_ts,start_time,physical_targets,schema_version FROM mysql.tidb_storage_class_transition_history WHERE state='RUNNING' ORDER BY table_id,start_ts,direction")?;
    let mut active = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() != 6 {
            return Err("invalid storage class transition poll row".into());
        }
        let table_id = row[0].parse::<i64>().map_err(|error| error.to_string())?;
        let start_ts = row[2].parse::<u64>().map_err(|error| error.to_string())?;
        let target = astersql_ddl::storage_class_transition::target_for_direction(&row[1])?;
        let targets: Vec<astersql_ddl::storage_class_transition::StorageClassTransitionTarget> =
            serde_json::from_str(&row[4]).map_err(|error| error.to_string())?;
        astersql_ddl::storage_class_transition::validate_targets(&targets)?;
        let mut operation =
            astersql_ddl::storage_class_transition::StorageClassTransitionOperation {
                status: astersql_ddl::storage_class_transition::StorageClassTransitionStatus {
                    table_schema: String::new(),
                    table_name: String::new(),
                    table_id,
                    partition_name: String::new(),
                    partition_id: 0,
                    direction: row[1].clone(),
                    total_replicas: 0,
                    completed_replicas: 0,
                    progress: 0.0,
                    progress_valid: false,
                    start_time: astersql_meta_model::TSConvert2Time(start_ts),
                    duration: chrono::Duration::zero(),
                    last_update_time: None,
                    status_valid: false,
                    physical_table_ids: Vec::new(),
                    schema_version: row[5].parse::<i64>().map_err(|error| error.to_string())?,
                    start_ts,
                },
                target: target.to_owned(),
                targets: targets.clone(),
            };
        astersql_ddl::storage_class_transition::set_targets(&mut operation);
        active.push(operation.clone());
        let mut ready = 0_u64;
        let mut total = 0_u64;
        let mut complete = true;
        for physical in &targets {
            let mut observed = false;
            let mut target_ready = 0_u64;
            let mut target_total = 0_u64;
            for store in stores.values() {
                match astersql_store_helper::CollectStorageClassStatus(
                    &store.Store.StatusAddress,
                    keyspace_id,
                    physical.physical_id,
                    target,
                ) {
                    Ok(status) => {
                        observed = true;
                        target_ready = target_ready.saturating_add(status.Ready);
                        target_total = target_total.saturating_add(status.Total);
                    }
                    Err(_) if store.Store.StateName == "Tombstone" => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            ready = ready.saturating_add(target_ready);
            total = total.saturating_add(target_total);
            complete &= observed && target_total != 0 && target_ready == target_total;
        }
        let now = chrono::Utc::now();
        operation.status.total_replicas = total;
        operation.status.completed_replicas = ready;
        operation.status.progress_valid = total != 0;
        operation.status.progress = if total == 0 {
            0.0
        } else {
            ready as f64 / total as f64
        };
        operation.status.last_update_time = Some(now);
        operation.status.status_valid = true;
        pool.storage_class_transition_manager().observe(&operation);
        if !complete {
            continue;
        }
        let state = "COMPLETED";
        let finish = format!(
            ",finish_time='{}',duration={}",
            now.format("%Y-%m-%d %H:%M:%S%.6f"),
            now.signed_duration_since(parse_transition_time(&row[3])?)
                .num_seconds()
                .max(0)
        );
        session.query(format!("UPDATE mysql.tidb_storage_class_transition_history SET total_replicas={total},completed_replicas={ready},state='{state}'{finish} WHERE table_id={table_id} AND start_ts={start_ts} AND direction='{}' AND state='RUNNING'", row[1].replace('\'', "''")))?;
        pool.storage_class_transition_manager().remove(&operation);
    }
    pool.storage_class_transition_manager()
        .retain_active(&active);
    Ok(())
}

fn prune_storage_class_transition_history(pool: &SystemSessionPool) -> Result<(), String> {
    let session = pool.acquire()?;
    let limit = session
        .query("SELECT @@global.tidb_storage_class_transition_history_size")?
        .first()
        .and_then(|row| row.first())
        .ok_or_else(|| "storage class transition history size is unavailable".to_owned())?
        .parse::<u64>()
        .map_err(|error| error.to_string())?;
    let rows = session.query(format!(
        "SELECT finish_time,table_id,start_ts,direction FROM mysql.tidb_storage_class_transition_history WHERE state IN ('COMPLETED','SUPERSEDED') ORDER BY finish_time DESC,table_id DESC,start_ts DESC,direction DESC LIMIT {limit},1"
    ))?;
    let Some(boundary) = rows.first() else {
        return Ok(());
    };
    if boundary.len() != 4 {
        return Err("invalid storage class transition history boundary".into());
    }
    let finish_time = boundary[0].replace('\'', "''");
    let table_id = boundary[1]
        .parse::<i64>()
        .map_err(|error| error.to_string())?;
    let start_ts = boundary[2]
        .parse::<u64>()
        .map_err(|error| error.to_string())?;
    let direction = boundary[3].replace('\'', "''");
    session.query(format!(
        "DELETE FROM mysql.tidb_storage_class_transition_history WHERE state IN ('COMPLETED','SUPERSEDED') AND (finish_time<'{finish_time}' OR (finish_time='{finish_time}' AND table_id<{table_id}) OR (finish_time='{finish_time}' AND table_id={table_id} AND start_ts<{start_ts}) OR (finish_time='{finish_time}' AND table_id={table_id} AND start_ts={start_ts} AND direction<='{direction}'))"
    ))?;
    Ok(())
}

type ExecutorFactory = dyn Fn() -> Result<Box<dyn DurableJobExecutor>, String> + Send + Sync;
type SubmitTableMode = dyn Fn(&str) -> Result<(), String> + Send + Sync;
type CancelSchemaWait = dyn Fn() + Send + Sync;

pub struct DomainSchemaLoader(pub std::sync::Weak<astersql_domain::Domain>);
impl astersql_ddl::SchemaLoader for DomainSchemaLoader {
    fn reload(&self) -> Result<(), astersql_ddl::SchemaLoaderError> {
        self.0
            .upgrade()
            .ok_or_else(|| astersql_ddl::SchemaLoaderError::new("normal Domain is closed"))?
            .reload()
            .map(|_| ())
            .map_err(|error| astersql_ddl::SchemaLoaderError::new(error.to_string()))
    }
}

struct Lease {
    owner: Arc<dyn Manager>,
    cancellation: Context,
}
impl JobLease for Lease {
    fn owner_epoch(&self) -> u64 {
        self.owner.OwnerEpoch()
    }
    fn is_owner(&self) -> bool {
        self.owner.IsOwner()
    }
    fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}
struct Worker {
    stop: mpsc::Sender<()>,
    thread: thread::JoinHandle<()>,
}
struct Lifecycle {
    started: bool,
    closed: bool,
    start_mode: StartMode,
    worker: Option<Worker>,
}

#[derive(Clone)]
struct UpgradeState {
    syncer: Arc<dyn astersql_ddl_serverstate::Syncer>,
    context: astersql_ddl_serverstate::SyncContext,
    upgrading: Arc<std::sync::atomic::AtomicBool>,
}
impl UpgradeState {
    fn sync(
        &self,
        lease: &Lease,
        runtime: &tokio::runtime::Runtime,
        force: bool,
    ) -> Result<(), String> {
        let changed = match self.syncer.watch_chan().recv_timeout(Duration::ZERO) {
            Ok(_) => true,
            Err(astersql_ddl_serverstate::SyncError::Timeout) => false,
            Err(_) => {
                self.syncer.rewatch(&self.context);
                true
            }
        };
        if !force && !changed {
            return Ok(());
        }
        let epoch = lease.owner_epoch();
        let info = self
            .syncer
            .get_global_state(&self.context.with_timeout(Duration::from_secs(3)))
            .map_err(|e| e.to_string())?;
        let upgrading = info.state == astersql_ddl_serverstate::STATE_UPGRADING;
        let op = if upgrading {
            astersql_owner::OpType::OpSyncUpgradingState
        } else {
            astersql_owner::OpType::OpNone
        };
        if !lease.is_owner() || lease.owner_epoch() != epoch || lease.is_cancelled() {
            return Err("not DDL owner".into());
        }
        runtime
            .block_on(lease.owner.SetOwnerOpValue(&lease.cancellation, op))
            .map_err(|e| e.to_string())?;
        self.upgrading
            .store(upgrading, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

pub struct NormalDdlService {
    owner: Arc<dyn Manager>,
    owner_runtime: Arc<tokio::runtime::Runtime>,
    cancellation: Context,
    pool: Arc<SystemSessionPool>,
    schema_loader: Arc<dyn astersql_ddl::SchemaLoader>,
    executor: Arc<ExecutorFactory>,
    submit: Arc<SubmitTableMode>,
    cancel_schema_wait: Arc<CancelSchemaWait>,
    campaign_enabled: bool,
    schema_runtime: Option<Arc<NormalSchemaRuntime>>,
    upgrade_state: Option<UpgradeState>,
    lifecycle: Mutex<Lifecycle>,
    last_error: Arc<Mutex<Option<String>>>,
}
impl NormalDdlService {
    pub fn new(
        owner: Arc<dyn Manager>,
        owner_runtime: Arc<tokio::runtime::Runtime>,
        cancellation: Context,
        pool: Arc<SystemSessionPool>,
        schema_loader: Arc<dyn astersql_ddl::SchemaLoader>,
        executor: Arc<ExecutorFactory>,
        submit: Arc<SubmitTableMode>,
        cancel_schema_wait: Arc<CancelSchemaWait>,
        campaign_enabled: bool,
    ) -> Self {
        Self {
            owner,
            owner_runtime,
            cancellation,
            pool,
            schema_loader,
            executor,
            submit,
            cancel_schema_wait,
            campaign_enabled,
            schema_runtime: None,
            upgrade_state: None,
            lifecycle: Mutex::new(Lifecycle {
                started: false,
                closed: false,
                start_mode: StartMode::Normal,
                worker: None,
            }),
            last_error: Arc::new(Mutex::new(None)),
        }
    }
    /// Attach the prepared ordinary schema resources before installing the service.
    pub fn with_schema_runtime(mut self, schema: Arc<NormalSchemaRuntime>) -> Self {
        self.pool = schema.pool.clone();
        self.schema_loader = schema.clone();
        self.schema_runtime = Some(schema);
        self
    }
    /// Install the normal policy and its shared cluster state together. The
    /// barrier factory retains the ordinary schema/MDL protocol.
    pub fn with_upgrade_policy<B, F>(
        mut self,
        state: Arc<dyn astersql_ddl_serverstate::Syncer>,
        context: astersql_ddl_serverstate::SyncContext,
        barrier: F,
        sequence: Arc<std::sync::atomic::AtomicI64>,
    ) -> Self
    where
        B: astersql_ddl::table_mode::DdlSchemaBarrier + 'static,
        F: Fn() -> Result<B, String> + Send + Sync + 'static,
    {
        let upgrading = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.upgrade_state = Some(UpgradeState {
            syncer: state.clone(),
            context: context.clone(),
            upgrading: upgrading.clone(),
        });
        let owner_id = self.owner.ID();
        self.executor = Arc::new(move || {
            Ok(Box::new(astersql_ddl::table_mode::NormalDdlExecutor {
                barrier: barrier()?,
                policy: astersql_ddl::normal_policy::NormalDdlJobPolicy {
                    state: state.clone(),
                    context: context.clone(),
                    owner_id: owner_id.clone(),
                    round_upgrading: Some(upgrading.clone()),
                },
                sequence: sequence.clone(),
            }))
        });
        self
    }
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }
}
impl DdlService for NormalDdlService {
    fn manages_schema_sync(&self) -> bool {
        self.schema_runtime.is_some()
    }

    fn start(&self, mode: StartMode) -> Result<(), String> {
        let mut state = self.lifecycle.lock().unwrap();
        if state.closed {
            return Err("normal DDL service is closed".into());
        }
        if state.started {
            return Ok(());
        }
        if matches!(mode, StartMode::Upgrade) && !self.campaign_enabled {
            return Err("DDL must be enabled when upgrading".into());
        }
        astersql_testkit_testfailpoint::inject_value(
            "github.com/pingcap/tidb/pkg/ddl/beforeDDLStart",
            &format!("{mode:?}"),
        );
        self.pool.start_dxf_worker()?;
        if self.campaign_enabled {
            if matches!(mode, StartMode::Upgrade) {
                self.owner_runtime
                    .block_on(self.owner.ForceToBeOwner(&self.cancellation))
                    .map_err(|e| e.to_string())?;
            }
            self.owner_runtime
                .block_on(self.owner.CampaignOwner(&[]))
                .map_err(|e| e.to_string())?;
            let pool = self.pool.clone();
            let owner = self.owner.clone();
            let cancellation = self.cancellation.clone();
            let make_executor = self.executor.clone();
            let schema_loader = self.schema_loader.clone();
            let error = self.last_error.clone();
            let upgrade_state = self.upgrade_state.clone();
            let owner_runtime = self.owner_runtime.clone();
            let (stop, receiver) = mpsc::channel();
            let thread = match thread::Builder::new()
                .name("normal-ddl-scheduler".into())
                .spawn(move || {
                    let lease = Lease {
                        owner,
                        cancellation,
                    };
                    let mut scheduler = JobScheduler::new(
                        JobWorker::new(WorkerType::General),
                        JobWorker::new(WorkerType::AddIndex),
                    );
                    let mut executor = None;
                    let mut owner_epoch = None;
                    let mut retry_state = true;
                    let mut next_transition_poll = Instant::now();
                    let mut next_transition_prune = Instant::now();
                    loop {
                        if lease.is_cancelled() {
                            break;
                        }
                        if lease.is_owner() {
                            let epoch = lease.owner_epoch();
                            let new_owner = owner_epoch != Some(epoch);
                            // Go checkAndUpdateClusterState runs before takeover
                            // reload and before queue loading. A failed publication
                            // must retry even if the watch event was consumed.
                            let state_result = upgrade_state.as_ref().map_or(Ok(()), |state| {
                                state.sync(&lease, &owner_runtime, new_owner || retry_state)
                            });
                            retry_state = state_result.is_err();
                            if let Err(message) = state_result {
                                *error.lock().unwrap() = Some(message);
                            } else {
                                if new_owner {
                                    executor = None;
                                    scheduler.close();
                                    scheduler = JobScheduler::new(
                                        JobWorker::new(WorkerType::General),
                                        JobWorker::new(WorkerType::AddIndex),
                                    );
                                    scheduler.must_reload_schemas_with(
                                        schema_loader.as_ref(),
                                        Duration::from_millis(200),
                                        || {
                                            lease.is_cancelled()
                                                || !lease.is_owner()
                                                || lease.owner_epoch() != epoch
                                        },
                                    );
                                    if lease.is_cancelled()
                                        || !lease.is_owner()
                                        || lease.owner_epoch() != epoch
                                    {
                                        continue;
                                    }
                                    owner_epoch = Some(epoch);
                                }
                                let result = (|| {
                                    if executor.is_none() {
                                        executor = Some(make_executor()?);
                                    }
                                    let mut session = pool.acquire()?;
                                    let scheduled = scheduler.schedule_persisted(
                                        &mut session,
                                        &lease,
                                        executor.as_mut().unwrap().as_mut(),
                                        0,
                                    )?;
                                    let now = Instant::now();
                                    if now >= next_transition_poll {
                                        if let Err(message) = poll_storage_class_transitions(&pool)
                                        {
                                            eprintln!("storage class transition poll: {message}");
                                        }
                                        next_transition_poll =
                                            now + STORAGE_CLASS_TRANSITION_POLL_INTERVAL;
                                    }
                                    if now >= next_transition_prune {
                                        if let Err(message) =
                                            prune_storage_class_transition_history(&pool)
                                        {
                                            eprintln!("storage class transition prune: {message}");
                                        }
                                        next_transition_prune =
                                            now + STORAGE_CLASS_TRANSITION_PRUNE_INTERVAL;
                                    }
                                    Ok(scheduled)
                                })();
                                let made_progress = match result {
                                    Ok(scheduled) => {
                                        *error.lock().unwrap() = None;
                                        scheduled > 0
                                    }
                                    Err(message) => {
                                        eprintln!("normal DDL scheduler: {message}");
                                        *error.lock().unwrap() = Some(message);
                                        false
                                    }
                                };
                                // A durable job advances one persisted schema/reorg stage per
                                // scheduling pass. Drain ready follow-up stages immediately;
                                // the idle wait is only for an empty, paused, or blocked queue.
                                if made_progress {
                                    continue;
                                }
                            }
                        }
                        if !lease.is_owner() {
                            pool.storage_class_transition_manager().clear();
                            owner_epoch = None;
                            retry_state = true;
                            executor = None;
                            scheduler.close();
                            scheduler = JobScheduler::new(
                                JobWorker::new(WorkerType::General),
                                JobWorker::new(WorkerType::AddIndex),
                            );
                        }
                        match receiver.recv_timeout(ddl_dispatch_loop_waiting_duration()) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }
                    scheduler.close();
                }) {
                Ok(thread) => thread,
                Err(error) => {
                    self.owner_runtime.block_on(self.owner.CampaignCancel());
                    return Err(error.to_string());
                }
            };
            state.worker = Some(Worker { stop, thread });
        }
        if let Some(schema) = &self.schema_runtime {
            if let Err(error) = schema.start() {
                drop(state);
                let _ = self.stop();
                return Err(error);
            }
        }
        state.start_mode = mode;
        state.started = true;
        Ok(())
    }

    fn start_mode(&self) -> StartMode {
        self.lifecycle.lock().unwrap().start_mode
    }
    fn stop(&self) -> Result<(), String> {
        let worker = {
            let mut state = self.lifecycle.lock().unwrap();
            if state.closed {
                return Ok(());
            }
            state.closed = true;
            state.worker.take()
        };
        self.cancellation.cancel();
        self.pool.stop_dxf_worker();
        if let Some(state) = &self.upgrade_state {
            state.context.cancel();
        }
        (self.cancel_schema_wait)();
        // The scheduler can be inside the shared schema loader when stop is
        // requested. Cancel publication before joining it, while keeping the
        // pool alive until all users have exited.
        if let Some(schema) = &self.schema_runtime {
            schema.context.Cancel();
            schema.min_cancel.cancel();
        }
        let joined = if let Some(worker) = worker {
            let _ = worker.stop.send(());
            worker
                .thread
                .join()
                .map_err(|_| "normal DDL scheduler panicked".to_owned())
        } else {
            Ok(())
        };
        self.owner_runtime.block_on(self.owner.Close());
        let schema_result = self.schema_runtime.as_ref().map_or(Ok(()), |s| s.close());
        self.pool.close();
        joined.and(schema_result)
    }
    fn local_id(&self) -> String {
        self.owner.ID()
    }
    fn owner_id(&self) -> Option<String> {
        self.owner_runtime
            .block_on(self.owner.GetOwnerID(&self.cancellation))
            .ok()
    }
    fn supports_persistent_actions(&self) -> bool {
        true
    }
    fn submit_persistent_job(
        &self,
        job: &mut astersql_meta_model::group_3::Job,
    ) -> Result<(), String> {
        if self.lifecycle.lock().unwrap().closed {
            return Err("normal DDL service is closed".into());
        }
        let state = self.upgrade_state.as_ref().map(|state| {
            Arc::new(super::system_session::JobSubmitServerState(
                state.syncer.clone(),
            )) as Arc<dyn astersql_ddl_jobsubmit::ServerState>
        });
        super::normal_ddl_submit::submit_and_wait(&self.pool, &self.cancellation, state, job)
    }
    fn storage_class_transition_statuses(
        &self,
    ) -> Result<Vec<astersql_ddl::storage_class_transition::StorageClassTransitionStatus>, String>
    {
        transition_statuses(&self.pool)
    }
    fn alter_table_mode(&self, target: &str) -> Result<(), String> {
        if self.lifecycle.lock().unwrap().closed {
            return Err("normal DDL service is closed".into());
        }
        (self.submit)(target)
    }
}
impl Drop for NormalDdlService {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Ordinary Domains fence both user transactions and borrowed internal SQL
/// sessions. Cross-keyspace Domains have only the latter.
pub struct NormalSchemaCoordinator {
    pub domain: std::sync::Weak<astersql_domain::Domain>,
    pub internal: Arc<astersql_domain_crossks::SchemaCoordinator>,
}
impl astersql_infoschema_issyncer::InfoSchemaCoordinator for NormalSchemaCoordinator {
    fn CheckOldRunningTxn(
        &self,
        jobs: &mut std::collections::HashMap<i64, astersql_infoschema_issyncer::JobMDL>,
    ) {
        self.internal.CheckOldRunningTxn(jobs);
        if let Some(manager) = self
            .domain
            .upgrade()
            .and_then(|domain| domain.schema_coordinator())
        {
            let mut shared = jobs
                .iter()
                .map(|(id, job)| {
                    (
                        *id,
                        Arc::new(astersql_session_sessmgr::mdldef::JobMDL {
                            ver: job.Ver,
                            table_ids: job.TableIDs.clone(),
                        }),
                    )
                })
                .collect();
            manager.CheckOldRunningTxn(&mut shared);
            jobs.retain(|id, _| shared.contains_key(id));
        }
    }
    fn KillNonFlashbackClusterConn(&self) {
        if let Some(manager) = self
            .domain
            .upgrade()
            .and_then(|domain| domain.schema_coordinator())
        {
            manager.KillNonFlashbackClusterConn();
        }
    }
}

/// Ordinary Domain schema resources, owned by its DDL service. Construction
/// reloads before internal workers start, as in Go Domain.Init/Start.
pub struct NormalSchemaRuntime {
    pub syncer: Arc<astersql_infoschema_issyncer::Syncer>,
    pub validator: Arc<astersql_infoschema_isvalidator::Validator>,
    pub pool: Arc<SystemSessionPool>,
    pub refresher: Arc<astersql_ddl_systable::MinJobIdRefresher>,
    pub(crate) protocol: Arc<dyn astersql_ddl_schemaver::Syncer>,
    pub(crate) context: astersql_ddl_schemaver::Context,
    pub(crate) min_cancel: astersql_ddl_systable::Cancellation,
    pub(crate) lifecycle: Mutex<SchemaLifecycle>,
}
pub(crate) struct SchemaLifecycle {
    pub(crate) started: bool,
    pub(crate) closed: bool,
    pub(crate) loops: Vec<thread::JoinHandle<()>>,
}
impl NormalSchemaRuntime {
    pub fn start(&self) -> Result<(), String> {
        let mut state = self.lifecycle.lock().unwrap();
        if state.closed || self.context.Done() {
            return Err("normal schema runtime is closed or cancelled".into());
        }
        if state.started {
            return Ok(());
        }
        // A failed partial start cancels and joins every successfully spawned
        // loop before releasing the pool or protocol.
        let result = (|| {
            let syncer = self.syncer.clone();
            let context = self.context.clone();
            state.loops.push(
                thread::Builder::new()
                    .name("normal-schema-sync".into())
                    .spawn(move || {
                        if let Err(e) = syncer.SyncLoop(context) {
                            eprintln!("normal schema sync: {e}");
                        }
                    })
                    .map_err(|e| e.to_string())?,
            );
            let syncer = self.syncer.clone();
            let context = self.context.clone();
            state.loops.push(
                thread::Builder::new()
                    .name("normal-mdl-check".into())
                    .spawn(move || {
                        if let Err(e) = syncer.MDLCheckLoop(context) {
                            eprintln!("normal MDL check: {e}");
                        }
                    })
                    .map_err(|e| e.to_string())?,
            );
            let protocol = self.protocol.clone();
            let context = self.context.clone();
            state.loops.push(
                thread::Builder::new()
                    .name("normal-job-schema-versions".into())
                    .spawn(move || protocol.SyncJobSchemaVerLoop(context))
                    .map_err(|e| e.to_string())?,
            );
            let refresher = self.refresher.clone();
            let cancel = self.min_cancel.clone();
            state.loops.push(
                thread::Builder::new()
                    .name("normal-min-job-id".into())
                    .spawn(move || {
                        refresher.start(&Default::default(), &cancel);
                    })
                    .map_err(|e| e.to_string())?,
            );
            Ok(())
        })();
        if result.is_ok() {
            state.started = true;
        }
        drop(state);
        if result.is_err() {
            let _ = self.close();
        }
        result
    }
    pub fn close(&self) -> Result<(), String> {
        let mut state = self.lifecycle.lock().unwrap();
        if state.closed {
            return Ok(());
        }
        state.closed = true;
        self.context.Cancel();
        self.min_cancel.cancel();
        let mut result = Ok(());
        for join in state.loops.drain(..) {
            if join.join().is_err() {
                result = Err("normal schema loop panicked".into());
            }
        }
        self.protocol.Close();
        astersql_infoschema_issyncer::SchemaValidator::Stop(self.validator.as_ref());
        self.pool.close();
        result
    }
    pub fn active_loop_count(&self) -> usize {
        self.lifecycle
            .lock()
            .unwrap()
            .loops
            .iter()
            .filter(|t| !t.is_finished())
            .count()
    }
}
impl astersql_ddl::SchemaLoader for NormalSchemaRuntime {
    fn reload(&self) -> Result<(), astersql_ddl::SchemaLoaderError> {
        self.syncer
            .ReloadWithContext(self.context.clone())
            .map_err(|e| astersql_ddl::SchemaLoaderError::new(e.to_string()))
    }
}
impl Drop for NormalSchemaRuntime {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl NormalSchemaRuntime {
    /// Prepare the public worker barrier for one elected owner's tenure.
    /// Each new tenure gets a new context; retiring it cannot revive old waits.
    pub fn schema_barrier(
        &self,
        domain: &Arc<astersql_domain::Domain>,
        owner: Arc<dyn Manager>,
        cancellation: Context,
        owner_id: String,
        etcd: Option<Arc<dyn astersql_ddl_schemaver::EtcdClient>>,
    ) -> astersql_ddl::schema_version::NormalDdlSchemaBarrier {
        let epoch = owner.OwnerEpoch();
        let context = self.context.WithDoneCheck(Arc::new(move || {
            cancellation.is_cancelled() || !owner.IsOwner() || owner.OwnerEpoch() != epoch
        }));
        let domain = Arc::downgrade(domain);
        let pool = self.pool.clone();
        astersql_ddl::schema_version::NormalDdlSchemaBarrier {
            syncer: self.protocol.clone(),
            context,
            etcd,
            snapshot: Box::new(move || {
                let domain = domain.upgrade().ok_or("normal Domain is closed")?;
                domain
                    .storage_handle()
                    .with_storage(|store| {
                        let version = store.CurrentVersion("global")?;
                        Ok::<_, astersql_kv::Error>(store.GetSnapshot(version))
                    })
                    .map_err(|e| e.to_string())
            }),
            session: Box::new(move || Ok(Box::new(pool.acquire()?))),
            mdl_enabled: astersql_sessionctx_vardef::IsMDLEnabled(),
            owner_id,
            nextgen: astersql_config_kerneltype::IsNextGen(),
        }
    }
}
