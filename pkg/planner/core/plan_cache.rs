// Copyright 2026 AsterSQL.
// Copyright 2022 PingCAP, Inc.
// Licensed under the Apache License, Version 2.0.

// 计划缓存（Plan Cache）相关的会话侧辅助函数。
//
// 覆盖参数值写入会话上下文、USE_PLAN_CACHE 提示判定，以及 Point Get
// 执行器是否可安全复用的条件检查（需自动提交、非事务内、非过期读，
// 且语句 schema 版本与当前 schema 版本一致）。

use crate::{Datum, PlanCacheStmt, PlanCacheValue};

/// Restore lock scope after a cached physical plan has been restored successfully.
pub fn RestoreCachedLockTargets(
    stmt_ctx: &stmtctx_dependency::StatementContext,
    value: &PlanCacheValue,
) {
    stmt_ctx.SetLogicalPlanLockTableIDs(value.lock_table_ids.clone());
}

/// 将执行参数写入已缓存语句的参数标记，并校验参数个数。
pub fn SetParameterValuesIntoSCtx(
    stmt: &mut PlanCacheStmt,
    params: Vec<Datum>,
) -> Result<(), String> {
    if stmt.Params.len() != params.len() {
        return Err("wrong parameter count".into());
    }
    // Go 会先求值每个参数，再把 Datum 写回对应 marker 并标记 Execute 状态。
    // 此边界接收的已经是求值后的 Datum，因此必须保留值而非只记录状态。
    for (marker, datum) in stmt.Params.iter_mut().zip(params) {
        marker.datum = Some(datum);
        marker.in_execute = true;
    }
    Ok(())
}
/// 判断预编译 SQL 或绑定（binding）是否带有 USE_PLAN_CACHE 提示。
pub fn containUsePlanCacheHintInPreparedSQLOrBinding(
    stmt: &PlanCacheStmt,
    binding_hint: bool,
    matched: bool,
) -> bool {
    stmt.HasUsePlanCacheHint || binding_hint && matched
}
/// 判断 Point Get 执行器是否可安全复用：自动提交、非事务、非 stale 读且 schema 版本一致。
pub fn IsSafeToReusePointGetExecutor(
    autocommit: bool,
    in_txn: bool,
    stale: bool,
    stmt_version: i64,
    schema_version: i64,
) -> bool {
    autocommit && !in_txn && !stale && stmt_version == schema_version
}

/// Refresh the table-dependent part of the cache key before lookup. The caller
/// handles the catalog version separately and replans on either mismatch.
pub fn planCachePreprocess(
    stmt: &mut PlanCacheStmt,
    mut resolve: impl FnMut(
        &crate::ast::CIStr,
        &crate::ast::CIStr,
    ) -> Result<crate::PlanCacheTable, String>,
    mut lock: impl FnMut(crate::PlanCacheTable) -> Option<crate::PlanCacheTable>,
) -> Result<bool, crate::PlanCacheError> {
    // Removing old IDs one at a time would erase an earlier entry after a swap.
    stmt.RelateVersion.clear();
    let mut changed = false;
    for i in 0..stmt.DBName().len() {
        let table = resolve(&stmt.DBName()[i], &stmt.TableNames()[i]).map_err(|err| {
            crate::PlanCacheError::new(format!("Schema change caused error: {err}"))
        })?;
        let id = table.id;
        let Some(current) = lock(table) else {
            stmt.RelateVersion.insert(id, u64::MAX);
            changed = true;
            continue;
        };
        let previous = &mut stmt.metadata_lock_tables[i];
        changed |= previous.id != current.id || previous.revision != current.revision;
        stmt.RelateVersion.insert(current.id, current.revision);
        *previous = current;
    }
    if changed {
        stmt.PointGet.TakeExecutor();
        stmt.PointGet.TakeColumnInfos();
    }
    Ok(changed)
}
