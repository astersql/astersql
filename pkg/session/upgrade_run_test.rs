// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
// http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::upgrade_run::{MdlInitPolicy, init_mdl_variable};
use astersql_sessionctx_vardef::{IsMDLEnabled, SetEnableMDL};
use astersql_store_mockstore_mockstorage::{KVStore, NewMockStorage};

pub(crate) struct MdlGuard(bool, std::sync::MutexGuard<'static, ()>);

pub(crate) fn mdl_guard() -> MdlGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    MdlGuard(IsMDLEnabled(), lock)
}

impl Drop for MdlGuard {
    fn drop(&mut self) {
        SetEnableMDL(self.0);
    }
}

#[test]
fn mdl_is_unchanged_when_reading_persisted_setting_fails() {
    let _guard = mdl_guard();
    let kv = KVStore::NewMemoryWithWallClockTSO();
    let store = NewMockStorage(kv.clone(), None).unwrap();
    SetEnableMDL(true);
    kv.FailNextBegin("metadata read failed");
    assert!(init_mdl_variable(store.as_ref(), MdlInitPolicy::KeepDisabledOnNull).is_err());
    assert!(IsMDLEnabled());
}

#[test]
fn mdl_is_unchanged_when_commit_fails() {
    let _guard = mdl_guard();
    let store = NewMockStorage(KVStore::NewMemoryWithWallClockTSO(), None).unwrap();
    let _scenario = fail::FailScenario::setup();
    fail::cfg("mockCommitErrorInNewTxn", "return(no_retry)").unwrap();
    SetEnableMDL(false);
    assert!(init_mdl_variable(store.as_ref(), MdlInitPolicy::ForceEnable).is_err());
    assert_eq!(IsMDLEnabled(), astersql_config_kerneltype::IsNextGen());
}
