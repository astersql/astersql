// Copyright 2026 AsterSQL.
// Copyright 2023 PingCAP, Inc.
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

use crate::engine_mgr::StoreHelper;
use crate::local::{
    BackendConfig, ImportClient, ImportClientFactory, NewBackend, NewIngestor, membuf,
};
use crate::{CancellationToken, EngineId, Result};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct Store;
impl StoreHelper for Store {
    fn GetTS(&self, token: &CancellationToken) -> Result<(i64, i64)> {
        token.check()?;
        Ok((42, 7))
    }
    fn GetTiKVCodec(&self) -> String {
        "api-v2".into()
    }
}

#[derive(Default)]
struct Factory(AtomicUsize);
impl ImportClientFactory for Factory {
    fn Create(&self, _: &CancellationToken, _: u64) -> Result<Arc<dyn ImportClient>> {
        panic!("no region jobs expected")
    }
    fn Close(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn allocate(pool: &Arc<membuf::Pool>) {
    let mut buffer = pool.NewBuffer(vec![]);
    assert!(
        matches!(buffer.AllocBytes(1),Some(membuf::AllocatedBytes::Borrowed(bytes)) if bytes.len()==1)
    );
    buffer.Destroy();
}

#[test]
fn TestIngestorWithoutLocalStorage() {
    let blocked = std::env::temp_dir().join(format!("blocked-{}", EngineId::new()));
    std::fs::write(&blocked, b"preserve").unwrap();
    let config = BackendConfig {
        local_store_dir: blocked.join("sorted-kv").to_string_lossy().into_owned(),
        store_write_bw_limit: 123,
        ..Default::default()
    };
    let store = Arc::new(Store);
    let factory = Arc::new(Factory::default());
    let ingestor = NewIngestor(
        config.clone(),
        Some(store.clone()),
        Some(factory.clone()),
        None,
    );
    assert_eq!(ingestor.GetWriteSpeedLimit(), 123);
    assert_eq!(ingestor.GetTiKVCodec(), "api-v2");
    assert_eq!(ingestor.GetTS(&Default::default()).unwrap(), (42, 7));
    allocate(&ingestor.buffer_pool);
    assert!(ingestor.TotalMemoryConsume() > 0);
    ingestor.Close();
    ingestor.Close();
    assert_eq!(ingestor.TotalMemoryConsume(), 0);
    assert_eq!(factory.0.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(&blocked).unwrap(), b"preserve");
    let failed = Arc::new(Factory::default());
    assert!(NewBackend(config, store.clone(), Some(failed.clone()), None).is_err());
    assert_eq!(failed.0.load(Ordering::SeqCst), 1);
    assert_eq!(store.GetTS(&Default::default()).unwrap(), (42, 7));
    std::fs::remove_file(blocked).unwrap();
}

#[test]
fn TestBackendAndIngestorBufferLifetimes() {
    let path = std::env::temp_dir().join(format!("ingest-pool-{}", EngineId::new()));
    let backend = NewBackend(
        BackendConfig {
            local_store_dir: path.to_string_lossy().into_owned(),
            ..Default::default()
        },
        Arc::new(Store),
        None,
        None,
    )
    .unwrap();
    assert!(Arc::ptr_eq(
        &backend.buffer_pool,
        &backend.engine_manager.buffer_pool
    ));
    allocate(&backend.engine_manager.buffer_pool);
    assert_eq!(
        backend.ingestor.TotalMemoryConsume(),
        backend.TotalMemoryConsume()
    );
    backend.CloseEngineMgr();
    assert!(!path.exists());
    assert!(backend.TotalMemoryConsume() > 0);
    allocate(&backend.buffer_pool);
    assert_eq!(
        backend.ingestor.TotalMemoryConsume(),
        backend.TotalMemoryConsume()
    );
    backend.Close();
    assert_eq!(backend.TotalMemoryConsume(), 0);
}
