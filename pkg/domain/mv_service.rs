// Copyright 2026 AsterSQL.

use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use astersql_ddl_notifier::{DDLNotifier, MVServiceHandlerID, SchemaChangeEvent};
use astersql_ddl_schemaver::{Context, EtcdClient};
use astersql_mvservice::{
    server_maintainer::Cancellation,
    service::{Helper, MVService},
    service_settings::{Config, TaskBackpressureConfig},
    task_handler::SessionPool,
};
use astersql_sessionctx_vardef::{
    DefTiDBMViewTaskThresholdCPU, DefTiDBMViewTaskThresholdMemory, TiDBMLogPurgeHistTime,
    TiDBMViewRefreshHistTime, TiDBMViewTaskMax, TiDBMViewTaskRefreshRatio,
    TiDBMViewTaskThresholdCPU, TiDBMViewTaskThresholdMemory,
};

use crate::domain::{Domain, DomainError};

const MVS_DDL_NOTIFY_KEY: &str = "/tidb/mvservice/ddl";

pub(crate) struct Maintenance {
    pub(crate) service: Arc<MVService>,
    cancel: Cancellation,
    etcd_context: Context,
    notifications: Option<mpsc::Receiver<()>>,
    notify: mpsc::SyncSender<()>,
    workers: Vec<JoinHandle<()>>,
}

impl Domain {
    pub fn register_mv_service(
        &self,
        pool: Arc<dyn SessionPool>,
        helper: Arc<dyn Helper>,
    ) -> Result<(), DomainError> {
        let mut current = self.mv_service.lock().unwrap();
        if self.is_closed() {
            return Err(DomainError::Closed);
        }
        if current.is_some() {
            return Ok(());
        }
        let cancel = Cancellation::default();
        let service = MVService::new(
            cancel.clone(),
            pool,
            helper,
            Config {
                task_backpressure: TaskBackpressureConfig {
                    cpu_threshold: DefTiDBMViewTaskThresholdCPU,
                    mem_threshold: DefTiDBMViewTaskThresholdMemory,
                    delay: Duration::from_millis(100),
                },
                ..Default::default()
            },
        );
        service.notify_ddl_change();
        let (notify, notifications) = mpsc::sync_channel(1);
        *current = Some(Maintenance {
            service,
            cancel,
            etcd_context: Context::Background(),
            notifications: Some(notifications),
            notify,
            workers: Vec::new(),
        });
        drop(current);
        for name in [
            TiDBMViewTaskMax,
            TiDBMViewTaskRefreshRatio,
            TiDBMViewTaskThresholdCPU,
            TiDBMViewTaskThresholdMemory,
            TiDBMViewRefreshHistTime,
            TiDBMLogPurgeHistTime,
        ] {
            self.apply_mv_service_sysvar(name);
        }
        Ok(())
    }

    pub fn register_mv_service_ddl_handler(&self, notifier: &DDLNotifier) {
        let current = self.mv_service.lock().unwrap();
        let Some(maintenance) = current.as_ref() else {
            return;
        };
        let service = Arc::downgrade(&maintenance.service);
        let notify = maintenance.notify.clone();
        notifier.RegisterHandler(
            MVServiceHandlerID,
            Box::new(move |_, event| {
                if is_mv_ddl(event)
                    && let Some(service) = service.upgrade()
                {
                    service.notify_ddl_change();
                    let _ = notify.try_send(());
                }
                Ok(())
            }),
        );
    }

    pub fn get_mv_service(&self) -> Option<Arc<MVService>> {
        self.mv_service
            .lock()
            .unwrap()
            .as_ref()
            .map(|m| Arc::clone(&m.service))
    }

    pub fn notify_mv_service_ddl(&self) {
        if let Some(maintenance) = self.mv_service.lock().unwrap().as_ref() {
            maintenance.service.notify_ddl_change();
            let _ = maintenance.notify.try_send(());
        }
    }

    pub fn start_mv_service(&self, etcd: Option<Arc<dyn EtcdClient>>) -> Result<(), DomainError> {
        let mut current = self.mv_service.lock().unwrap();
        if self.is_closed() {
            return Err(DomainError::Closed);
        }
        let maintenance = current
            .as_mut()
            .ok_or_else(|| DomainError::Worker("failed to register MV service".into()))?;
        if !maintenance.workers.is_empty() {
            return Ok(());
        }
        if let Err(error) = maintenance.start_workers(etcd) {
            let maintenance = current.take().unwrap();
            drop(current);
            maintenance.stop(true);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn stop_mv_service(&self) {
        let maintenance = self.mv_service.lock().unwrap().take();
        if let Some(maintenance) = maintenance {
            maintenance.stop(true);
        }
    }

    pub(crate) fn cancel_mv_service_on_drop(&mut self) {
        if let Some(maintenance) = self.mv_service.get_mut().unwrap().take() {
            // The final Domain reference can belong to a SQL maintenance worker.
            // It cannot join the scheduler that is waiting for that worker.
            maintenance.stop(false);
        }
    }
}

impl Maintenance {
    fn start_workers(&mut self, etcd: Option<Arc<dyn EtcdClient>>) -> Result<(), DomainError> {
        let service = Arc::clone(&self.service);
        self.workers
            .push(spawn("mvService", move || service.run())?);
        if let Some(etcd) = etcd {
            let context = self.etcd_context.clone();
            let notify_client = Arc::clone(&etcd);
            let notifications = self.notifications.take().unwrap();
            self.workers.push(spawn("mvServiceNotify", move || {
                while !context.Cancelled() {
                    match notifications.recv_timeout(Duration::from_millis(100)) {
                        Ok(()) => {
                            if let Err(error) =
                                notify_client.Put(&context, MVS_DDL_NOTIFY_KEY, "", None)
                                && !context.Cancelled()
                            {
                                astersql_util_logutil::log::background_logger()
                                    .warn(format!("broadcast MV DDL: {error}"));
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?);
            let context = self.etcd_context.clone();
            let service = Arc::clone(&self.service);
            self.workers.push(spawn("watchMVSMetaChange", move || {
                let mut failures = 0;
                while !context.Cancelled() {
                    let watch = etcd.Watch(&context, MVS_DDL_NOTIFY_KEY, false, 0);
                    // Also cover changes during a disconnected watch.
                    service.notify_ddl_change();
                    while !context.Cancelled() {
                        match watch.RecvTimeout(Duration::from_millis(100)) {
                            Ok(response)
                                if response.Error.is_none() && response.CompactRevision == 0 =>
                            {
                                failures = 0;
                                if !response.Events.is_empty() {
                                    service.notify_ddl_change();
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            _ => break,
                        }
                    }
                    failures += 1;
                    if !context.Cancelled() {
                        astersql_util_logutil::log::background_logger().warn("MV DDL watch closed");
                    }
                    if failures > 10 {
                        context.Wait(Duration::from_secs(failures));
                    }
                }
            })?);
        }
        Ok(())
    }

    fn stop(self, join: bool) {
        self.cancel.cancel();
        self.etcd_context.Cancel();
        if join {
            for worker in self.workers {
                let _ = worker.join();
            }
        }
    }
}

fn spawn(
    name: &str,
    operation: impl FnOnce() + Send + 'static,
) -> Result<JoinHandle<()>, DomainError> {
    let name = name.to_owned();
    thread::Builder::new()
        .name(name.clone())
        .spawn(move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)).is_err() {
                astersql_metrics::metrics::PanicCounter
                    .with_label_values(&[astersql_metrics::metrics::LabelDomain])
                    .inc();
                astersql_metrics::MVServiceTaskStatusGaugeVec
                    .with_label_values(&["service", "panic"])
                    .inc();
                astersql_util_logutil::log::background_logger()
                    .warn(format!("panic in MV service domain loop {name}"));
            }
        })
        .map_err(|error| DomainError::Worker(error.to_string()))
}

fn is_mv_ddl(event: &SchemaChangeEvent) -> bool {
    use astersql_meta_model::group_3::*;
    let table = match event.GetType() {
        ACTION_CREATE_TABLE => event.GetCreateTableInfo(),
        ACTION_DROP_TABLE => event.GetDropTableInfo(),
        ACTION_ALTER_MATERIALIZED_VIEW_REFRESH
        | ACTION_ALTER_MATERIALIZED_VIEW_ATTRIBUTES
        | ACTION_ALTER_MATERIALIZED_VIEW_LOG_PURGE
        | ACTION_MVIEW_REFRESH_OUT_OF_PLACE_CUTOVER => return true,
        _ => return false,
    };
    table.is_some_and(|table| {
        table.MaterializedView.is_some() || table.MaterializedViewLog.is_some()
    })
}
