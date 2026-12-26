// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::keyspace_jobs::{count_keyspace, serve};
use super::keyspace_jobs_test::SERIAL;
use astersql_domain_crossks as ks;
use astersql_session::runtime::{CreateAnalyzeSession, crossks_session_pool::CrossKSSessionPool};
use std::sync::{Arc, mpsc};
use std::time::Duration;

struct Target;
impl ks::Store for Target {
    fn keyspace(&self) -> &str {
        "dxf-new"
    }
    fn close(&self) -> Result<(), ks::ManagerError> {
        Ok(())
    }
}
impl ks::InfoCache for Target {}
// Any attempt to submit DDL while observing the queue is a test failure.
impl ks::DdlBackend for Target {
    fn resolve_database(&self, _: i64) -> Result<Option<String>, ks::Error> {
        unreachable!()
    }
    fn resolve_table(&self, _: i64, _: i64) -> Result<Option<(String, ks::TableMode)>, ks::Error> {
        unreachable!()
    }
    fn session_variables(&self) -> Result<ks::SessionVariables, ks::Error> {
        unreachable!()
    }
    fn refresh_server_state(&self) -> Result<(), ks::Error> {
        unreachable!()
    }
    fn submit(&self, _: &mut ks::AlterTableModeJob) -> Result<(), ks::Error> {
        unreachable!()
    }
    fn notify_owner(&self) -> Result<(), ks::Error> {
        unreachable!()
    }
    fn history_job(&self, _: i64) -> Result<Option<ks::HistoryJobState>, ks::Error> {
        unreachable!()
    }
}

struct Factory {
    target: Arc<astersql_domain::Domain>,
    started: mpsc::Sender<()>,
    unblock: ks::Cancellation,
}
impl ks::RuntimeFactory for Factory {
    fn create(&self, name: &str) -> Result<Arc<ks::SessionManager>, ks::ManagerError> {
        if name == "poll-slow" {
            self.started.send(()).unwrap();
            let _ = self.unblock.wait_backoff(Duration::from_secs(10));
            return Err(ks::ManagerError("poll store unavailable".into()));
        }
        if name != "dxf-new" {
            return Err(ks::ManagerError("ENTRY_NOT_FOUND".into()));
        }
        Ok(Arc::new(ks::SessionManager::new(
            Arc::new(Target),
            Arc::new(Target),
            CrossKSSessionPool::new(self.target.clone()),
            Arc::new(ks::new_schema_coordinator()),
            Arc::new(ks::DdlClient::new(Arc::new(Target))),
            vec![],
        )))
    }
}

#[test]
fn TestKeyspaceActiveJobsDXFRuntime() {
    let _guard = SERIAL.lock().unwrap();
    let (system, _) = CreateAnalyzeSession().unwrap();
    let (target, _) = CreateAnalyzeSession().unwrap();
    let (tx, rx) = mpsc::channel();
    let unblock = ks::Cancellation::default();
    let manager = ks::new_manager(
        false,
        "SYSTEM",
        Arc::new(Factory {
            target: target.clone(),
            started: tx,
            unblock: unblock.clone(),
        }),
    );
    system.install_cross_ks_manager(manager.clone());
    let check = |ctx: &ks::Cancellation, name: &str| count_keyspace(&system, ctx, name);
    let post = || serve("POST", br#"{"keyspaces":["dxf-new"]}"#, None, check);
    let disconnect = ks::Cancellation::default();
    let (observed, closed) = mpsc::channel();
    std::thread::scope(|scope| {
        let poll = scope.spawn(|| {
            serve(
                "POST",
                br#"{"keyspaces":["poll-slow"]}"#,
                Some(&mut || {
                    if disconnect.is_cancelled() {
                        observed.send(()).unwrap();
                        true
                    } else {
                        false
                    }
                }),
                check,
            )
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(manager.get("dxf-new").is_none());
        let cold = system
            .acquire_ks_runtime("dxf-new", "DXF/test/cold")
            .unwrap();
        assert_eq!(cold.store().keyspace(), "dxf-new");
        assert_eq!(post().unwrap_err().0, 429);
        disconnect.cancel();
        closed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!poll.is_finished());
        assert_eq!(post().unwrap_err().0, 429);
        unblock.cancel();
        assert_eq!(
            poll.join().unwrap().unwrap()["keyspaces"][0]["error"],
            "poll store unavailable"
        );
        cold.release(false);
    });
    let before = manager.acquire("dxf-new", "DXF/test/before-poll").unwrap();
    let pool = before.system_session_pool();
    before.release(false);
    assert_eq!(
        post().unwrap(),
        serde_json::json!({"keyspaces":[{"keyspace":"dxf-new","ddl_jobs":0,"import_jobs":0}]})
    );
    assert_eq!(manager.active_holder_len("dxf-new"), Some(0));
    let after = manager.acquire("dxf-new", "DXF/test/after-poll").unwrap();
    assert!(Arc::ptr_eq(&pool, &after.system_session_pool()));
    after.release(false);
    assert!(
        check(&ks::Cancellation::default(), "missing")
            .unwrap_err()
            .contains("ENTRY_NOT_FOUND")
    );
    manager.close();
    target.close();
    system.close();
}
