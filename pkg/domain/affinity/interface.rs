// Copyright 2026 AsterSQL.
// Copyright 2025 PingCAP, Inc.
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

// Affinity 包级对外接口。
//
// 维护进程内单例 `PackageState`（当前 Manager 与可选 PD Client），
// 对外提供创建 / 删除 / 查询 Affinity Group 的便捷函数。
// Affinity Group：将一组 key range 声明为亲和集合，便于 PD（Placement Driver）调度。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::manager::{
    AffinityError, AffinityGroupKeyRange, AffinityGroupState, Context, Manager, PdClient,
    new_mock_manager, new_pd_manager,
};

/// 删除 Affinity Group 时的最大重试次数（不含首次尝试）。
pub const MAX_RETRY_TIMES: usize = 3;
/// 两次删除重试之间的等待间隔。
pub const RETRY_INTERVAL: Duration = Duration::from_millis(200);

/// 包级共享状态：当前 Manager 实现与可选的 PD Client。
struct PackageState {
    manager: Arc<dyn Manager>,
    pd_client: Option<Arc<dyn PdClient>>,
}

/// 惰性初始化并返回包级 `PackageState` 的读写锁。
fn package_state() -> &'static RwLock<PackageState> {
    static STATE: OnceLock<RwLock<PackageState>> = OnceLock::new();
    STATE.get_or_init(|| {
        RwLock::new(PackageState {
            manager: new_mock_manager(),
            pd_client: None,
        })
    })
}

/// 初始化包级 Manager：有 PD Client 时用 PdManager，否则用 MockManager。
pub fn init_manager(pd_client: Option<Arc<dyn PdClient>>) {
    let manager = pd_client
        .clone()
        .map(new_pd_manager)
        .unwrap_or_else(new_mock_manager);
    *package_state()
        .write()
        .expect("affinity package state lock poisoned") = PackageState { manager, pd_client };
}

/// 若指定 Affinity Group 尚不存在则创建；空输入直接成功。
pub fn create_groups_if_not_exists(
    ctx: &dyn Context,
    groups: &HashMap<String, Vec<AffinityGroupKeyRange>>,
) -> Result<(), AffinityError> {
    if groups.is_empty() {
        return Ok(());
    }
    let manager = package_state()
        .read()
        .expect("affinity package state lock poisoned")
        .manager
        .clone();
    retry_create(ctx, || {
        manager.create_affinity_groups_if_not_exists(ctx, groups)
    })
}

/// 批量删除 Affinity Group；空输入直接成功。
pub fn delete_groups(ctx: &dyn Context, ids: &[String]) -> Result<(), AffinityError> {
    if ids.is_empty() {
        return Ok(());
    }
    package_state()
        .read()
        .expect("affinity package state lock poisoned")
        .manager
        .delete_affinity_groups(ctx, ids)
}

/// 带重试的批量删除：最多重试 `MAX_RETRY_TIMES` 次，间隔 `RETRY_INTERVAL`。
pub fn delete_groups_with_retry(ctx: &dyn Context, ids: &[String]) -> Result<(), AffinityError> {
    retry_delete(ctx, ids, || delete_groups(ctx, ids))
}

/// Use the same retry policy for a domain-specific PD client and the package manager.
pub fn retry_delete(
    ctx: &dyn Context,
    ids: &[String],
    mut delete: impl FnMut() -> Result<(), AffinityError>,
) -> Result<(), AffinityError> {
    if ids.is_empty() {
        return Ok(());
    }
    retry(ctx, &mut delete, |_| true).inspect_err(|err| {
        if check_context(ctx).is_ok() {
            log::error!(target: "astersql_domain_affinity",
                "Failed to delete affinity groups after retries; error={err}; groupIDs={ids:?}");
        }
    })
}

/// PD may have accepted a partial batch. Repeat the idempotent create on
/// transport errors, 5xx and unresolved fallback POST conflicts.
pub fn retry_create(
    ctx: &dyn Context,
    operation: impl FnMut() -> Result<(), AffinityError>,
) -> Result<(), AffinityError> {
    retry(ctx, operation, |err| {
        err.retry_create_conflict() || err.status_code().is_none_or(|status| status >= 500)
    })
}

fn check_context(ctx: &dyn Context) -> Result<(), AffinityError> {
    if ctx.is_cancelled() {
        return Err(AffinityError::new("context cancelled"));
    }
    if ctx
        .deadline()
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return Err(AffinityError::new("context deadline exceeded"));
    }
    Ok(())
}

fn retry(
    ctx: &dyn Context,
    mut operation: impl FnMut() -> Result<(), AffinityError>,
    retryable: impl Fn(&AffinityError) -> bool,
) -> Result<(), AffinityError> {
    let mut retries = 0;
    loop {
        check_context(ctx)?;
        let Err(err) = operation() else { return Ok(()) };
        check_context(ctx)?;
        if retries == MAX_RETRY_TIMES || !retryable(&err) {
            return Err(err);
        }
        retries += 1;
        let until = Instant::now() + RETRY_INTERVAL;
        let until = ctx.deadline().map_or(until, |d| d.min(until));
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            check_context(ctx)?;
            thread::sleep(left.min(Duration::from_millis(5)));
        }
    }
}

/// 按 id 列表查询 Affinity Group 状态；空列表返回空 Map。
pub fn get_groups(
    ctx: &dyn Context,
    ids: &[String],
) -> Result<HashMap<String, AffinityGroupState>, AffinityError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    package_state()
        .read()
        .expect("affinity package state lock poisoned")
        .manager
        .get_affinity_groups(ctx, ids)
}

/// 查询指定 Affinity Group 状态；空 ID 或未配置 PD Client 时返回空 Map。
pub fn get_group_states(
    ctx: &dyn Context,
    ids: &[String],
) -> Result<HashMap<String, AffinityGroupState>, AffinityError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let client = package_state()
        .read()
        .expect("affinity package state lock poisoned")
        .pd_client
        .clone();
    match client {
        Some(client) => new_pd_manager(client).get_affinity_groups(ctx, ids),
        None => Ok(HashMap::new()),
    }
}

/// 测试辅助：临时替换包级 PD Client，返回恢复闭包。
pub fn set_pd_client_for_test(client: Option<Arc<dyn PdClient>>) -> impl FnOnce() {
    let original = {
        let mut state = package_state()
            .write()
            .expect("affinity package state lock poisoned");
        std::mem::replace(&mut state.pd_client, client)
    };
    move || {
        package_state()
            .write()
            .expect("affinity package state lock poisoned")
            .pd_client = original;
    }
}
