// Copyright 2026 AsterSQL.
// Copyright 2015 PingCAP, Inc.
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

// Copyright 2013 The ql Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license in LICENSES/QL-LICENSE.

// Session bootstrap（系统初始化）与版本升级核心逻辑。
//
// 首次启动时由 DDL Owner 创建 mysql/sys 系统库表、写入 bootstrap 标志与全局变量；
// 已初始化集群则走 upgrade。对应 Go `bootstrap.go`。

#![allow(dead_code, non_snake_case, non_upper_case_globals)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use astersql_meta_metadef as metadef;

/// Build an isolated Domain from a shared, fully bootstrapped in-memory image.
///
/// Bootstrap upgrade tests need a real SQL/KV bootstrap baseline, but rebuilding
/// every system table for every matrix entry obscures the upgrade being tested.
/// The immutable image is initialized once; each caller receives an independent
/// MVCC fork with its own Domain, transactions, TSO allocation and failure state.
#[doc(hidden)]
pub fn CreateBootstrapUpgradeTestSession() -> (
    std::sync::Arc<astersql_domain::Domain>,
    crate::runtime::ConcreteSession,
) {
    use std::sync::{Arc, OnceLock};

    fn domain_from_kv(
        kv: astersql_store_mockstore_mockstorage::KVStore,
    ) -> Arc<astersql_domain::Domain> {
        let storage = Arc::try_unwrap(
            astersql_store_mockstore_mockstorage::NewMockStorage(kv, None)
                .expect("create bootstrap upgrade mock storage"),
        )
        .ok()
        .expect("bootstrap upgrade storage must have one owner");
        let mut config = astersql_domain::DomainConfig::default();
        config.schema_lease = Duration::ZERO;
        config.stats_lease = Duration::ZERO;
        let domain = Arc::new(astersql_domain::Domain::new(
            storage,
            Arc::new(astersql_domain::KvInfoSchemaLoader::new()),
            config,
        ));
        domain.init().expect("initialize bootstrap upgrade Domain");
        domain
    }

    static BASELINE: OnceLock<(
        astersql_store_mockstore_mockstorage::KVStore,
        Arc<astersql_domain::Domain>,
    )> = OnceLock::new();
    let baseline = BASELINE.get_or_init(|| {
        let kv = astersql_store_mockstore_mockstorage::KVStore::NewMemoryWithWallClockTSO();
        let domain = domain_from_kv(kv.clone());
        let session = crate::runtime::BootstrapCanonicalDomain(Arc::clone(&domain))
            .expect("create bootstrap upgrade baseline");
        drop(session);
        (kv, domain)
    });
    let domain = domain_from_kv(baseline.0.ForkForTest());
    let session = crate::runtime::ConcreteSession::new(Arc::clone(&domain));
    (domain, session)
}

/// 分布式 DDL Owner 锁在 etcd 上的键前缀。
pub const bootstrapOwnerKey: &str = "/tidb/distributeDDLOwnerLock/";
/// mysql.tidb 中布尔 True 字面量。
pub const varTrue: &str = "True";
/// mysql.tidb 中布尔 False 字面量。
pub const varFalse: &str = "False";
/// 标记集群是否已完成 bootstrap 的变量名。
pub const bootstrappedVar: &str = "bootstrapped";
/// 记录当前 bootstrap/升级版本号的变量名。
pub const tidbServerVersionVar: &str = "tidb_server_version";
/// 系统时区变量名。
pub const tidbSystemTZ: &str = "system_tz";
/// 新排序规则（new collation）是否启用的变量名。
pub const TidbNewCollationEnabled: &str = "new_collation_enabled";
/// 默认查询内存配额变量名。
pub const tidbDefMemoryQuotaQuery: &str = "default_memory_quota_query";
/// 默认 OOM（内存耗尽）动作变量名。
pub const tidbDefOOMAction: &str = "default_oom_action";
/// DDL 系统表版本变量名。
pub const tidbDDLTableVersion: &str = "ddl_table_version";
/// 集群 ID 变量名。
pub const tidbClusterID: &str = "cluster_id";
/// 内部 bootstrap SQL 执行超时。
pub const internalSQLTimeout: Duration = Duration::from_secs(75);
/// 测试中是否允许执行 bootstrap SQL 文件的开关。
pub static runBootstrapSQLFile: AtomicBool = AtomicBool::new(false);

/// Bootstrap 流程中可能出现的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapError<E> {
    /// 下层运行时返回的外部错误。
    External(E),
    /// 期望的结果集缺失。
    MissingRecordSet,
    /// 缺少必要的系统变量。
    MissingVariable(String),
    /// bootstrap 版本号无法解析。
    InvalidBootstrapVersion(String),
    /// 旧密码十六进制解码失败。
    InvalidPasswordHex,
    /// 系统表不满足约束（如分区、AUTO_ID_CACHE=1）。
    InvalidSystemTable(&'static str),
}

impl<E> From<E> for BootstrapError<E> {
    fn from(error: E) -> Self {
        Self::External(error)
    }
}

/// 内部 SQL 绑定参数值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlValue {
    String(String),
    Integer(i64),
    Boolean(bool),
}

/// 系统表基础元信息：保留 ID、表名与建表 SQL。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableBasicInfo {
    /// 系统表保留 ID，须单调且不复用。
    pub id: i64,
    /// 表名。
    pub name: &'static str,
    /// 首次 bootstrap 时执行的建表 SQL。
    pub create_sql: &'static str,
}

/// 系统库基础元信息及其包含的表列表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatabaseBasicInfo {
    /// 系统库保留 ID。
    pub id: i64,
    /// 库名（如 `mysql`、`sys`）。
    pub name: &'static str,
    /// 该库下的系统表列表。
    pub tables: &'static [TableBasicInfo],
}

/// 按 next-gen schema 版本增量引入的系统库表集合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub struct versionedBootstrapSchema {
    /// 引入该批表的 schema 版本。
    pub version: i32,
    /// 该版本新增或补齐的数据库定义。
    pub databases: &'static [DatabaseBasicInfo],
    /// These tables are created only by NextGen bootstrap.
    pub nextgen_only: bool,
}

const BASE_TABLES: &[TableBasicInfo] = &[
    TableBasicInfo {
        id: metadef::UserTableID,
        name: astersql_meta_metadef::UserTableName,
        create_sql: metadef::CreateUserTable,
    },
    TableBasicInfo {
        id: metadef::PasswordHistoryTableID,
        name: astersql_meta_metadef::PasswordHistoryTableName,
        create_sql: metadef::CreatePasswordHistoryTable,
    },
    TableBasicInfo {
        id: metadef::GlobalPrivTableID,
        name: astersql_meta_metadef::GlobalPrivTableName,
        create_sql: metadef::CreateGlobalPrivTable,
    },
    TableBasicInfo {
        id: metadef::DBTableID,
        name: astersql_meta_metadef::DBTableName,
        create_sql: metadef::CreateDBTable,
    },
    TableBasicInfo {
        id: metadef::TablesPrivTableID,
        name: astersql_meta_metadef::TablesPrivTableName,
        create_sql: metadef::CreateTablesPrivTable,
    },
    TableBasicInfo {
        id: metadef::ColumnsPrivTableID,
        name: astersql_meta_metadef::ColumnsPrivTableName,
        create_sql: metadef::CreateColumnsPrivTable,
    },
    TableBasicInfo {
        id: metadef::GlobalVariablesTableID,
        name: astersql_meta_metadef::GlobalVariablesTableName,
        create_sql: metadef::CreateGlobalVariablesTable,
    },
    TableBasicInfo {
        id: metadef::TiDBTableID,
        name: astersql_meta_metadef::TiDBTableName,
        create_sql: metadef::CreateTiDBTable,
    },
    TableBasicInfo {
        id: metadef::HelpTopicTableID,
        name: astersql_meta_metadef::HelpTopicTableName,
        create_sql: metadef::CreateHelpTopicTable,
    },
    TableBasicInfo {
        id: metadef::StatsMetaTableID,
        name: astersql_meta_metadef::StatsMetaTableName,
        create_sql: metadef::CreateStatsMetaTable,
    },
    TableBasicInfo {
        id: metadef::StatsHistogramsTableID,
        name: astersql_meta_metadef::StatsHistogramsTableName,
        create_sql: metadef::CreateStatsHistogramsTable,
    },
    TableBasicInfo {
        id: metadef::StatsBucketsTableID,
        name: astersql_meta_metadef::StatsBucketsTableName,
        create_sql: metadef::CreateStatsBucketsTable,
    },
    TableBasicInfo {
        id: metadef::GCDeleteRangeTableID,
        name: astersql_meta_metadef::GCDeleteRangeTableName,
        create_sql: metadef::CreateGCDeleteRangeTable,
    },
    TableBasicInfo {
        id: metadef::GCDeleteRangeDoneTableID,
        name: astersql_meta_metadef::GCDeleteRangeDoneTableName,
        create_sql: metadef::CreateGCDeleteRangeDoneTable,
    },
    TableBasicInfo {
        id: metadef::StatsFeedbackTableID,
        name: astersql_meta_metadef::StatsFeedbackTableName,
        create_sql: metadef::CreateStatsFeedbackTable,
    },
    TableBasicInfo {
        id: metadef::RoleEdgesTableID,
        name: astersql_meta_metadef::RoleEdgesTableName,
        create_sql: metadef::CreateRoleEdgesTable,
    },
    TableBasicInfo {
        id: metadef::DefaultRolesTableID,
        name: astersql_meta_metadef::DefaultRolesTableName,
        create_sql: metadef::CreateDefaultRolesTable,
    },
    TableBasicInfo {
        id: metadef::BindInfoTableID,
        name: astersql_meta_metadef::BindInfoTableName,
        create_sql: metadef::CreateBindInfoTable,
    },
    TableBasicInfo {
        id: metadef::StatsTopNTableID,
        name: astersql_meta_metadef::StatsTopNTableName,
        create_sql: metadef::CreateStatsTopNTable,
    },
    TableBasicInfo {
        id: metadef::ExprPushdownBlacklistTableID,
        name: astersql_meta_metadef::ExprPushdownBlacklistTableName,
        create_sql: metadef::CreateExprPushdownBlacklistTable,
    },
    TableBasicInfo {
        id: metadef::OptRuleBlacklistTableID,
        name: astersql_meta_metadef::OptRuleBlacklistTableName,
        create_sql: metadef::CreateOptRuleBlacklistTable,
    },
    TableBasicInfo {
        id: metadef::StatsExtendedTableID,
        name: astersql_meta_metadef::StatsExtendedTableName,
        create_sql: metadef::CreateStatsExtendedTable,
    },
    TableBasicInfo {
        id: metadef::StatsFMSketchTableID,
        name: astersql_meta_metadef::StatsFMSketchTableName,
        create_sql: metadef::CreateStatsFMSketchTable,
    },
    TableBasicInfo {
        id: metadef::GlobalGrantsTableID,
        name: astersql_meta_metadef::GlobalGrantsTableName,
        create_sql: metadef::CreateGlobalGrantsTable,
    },
    TableBasicInfo {
        id: metadef::CapturePlanBaselinesBlacklistTableID,
        name: astersql_meta_metadef::CapturePlanBaselinesBlacklistTableName,
        create_sql: metadef::CreateCapturePlanBaselinesBlacklistTable,
    },
    TableBasicInfo {
        id: metadef::ColumnStatsUsageTableID,
        name: astersql_meta_metadef::ColumnStatsUsageTableName,
        create_sql: metadef::CreateColumnStatsUsageTable,
    },
    TableBasicInfo {
        id: metadef::TableCacheMetaTableID,
        name: astersql_meta_metadef::TableCacheMetaTableName,
        create_sql: metadef::CreateTableCacheMetaTable,
    },
    TableBasicInfo {
        id: metadef::AnalyzeOptionsTableID,
        name: astersql_meta_metadef::AnalyzeOptionsTableName,
        create_sql: metadef::CreateAnalyzeOptionsTable,
    },
    TableBasicInfo {
        id: metadef::StatsHistoryTableID,
        name: astersql_meta_metadef::StatsHistoryTableName,
        create_sql: metadef::CreateStatsHistoryTable,
    },
    TableBasicInfo {
        id: metadef::StatsMetaHistoryTableID,
        name: astersql_meta_metadef::StatsMetaHistoryTableName,
        create_sql: metadef::CreateStatsMetaHistoryTable,
    },
    TableBasicInfo {
        id: metadef::AnalyzeJobsTableID,
        name: astersql_meta_metadef::AnalyzeJobsTableName,
        create_sql: metadef::CreateAnalyzeJobsTable,
    },
    TableBasicInfo {
        id: metadef::AdvisoryLocksTableID,
        name: astersql_meta_metadef::AdvisoryLocksTableName,
        create_sql: metadef::CreateAdvisoryLocksTable,
    },
    TableBasicInfo {
        id: metadef::PlanReplayerStatusTableID,
        name: astersql_meta_metadef::PlanReplayerStatusTableName,
        create_sql: metadef::CreatePlanReplayerStatusTable,
    },
    TableBasicInfo {
        id: metadef::PlanReplayerTaskTableID,
        name: astersql_meta_metadef::PlanReplayerTaskTableName,
        create_sql: metadef::CreatePlanReplayerTaskTable,
    },
    TableBasicInfo {
        id: metadef::StatsTableLockedTableID,
        name: astersql_meta_metadef::StatsTableLockedTableName,
        create_sql: metadef::CreateStatsTableLockedTable,
    },
    TableBasicInfo {
        id: metadef::TiDBTTLTableStatusTableID,
        name: astersql_meta_metadef::TiDBTTLTableStatusTableName,
        create_sql: metadef::CreateTiDBTTLTableStatusTable,
    },
    TableBasicInfo {
        id: metadef::TiDBTTLTaskTableID,
        name: astersql_meta_metadef::TiDBTTLTaskTableName,
        create_sql: metadef::CreateTiDBTTLTaskTable,
    },
    TableBasicInfo {
        id: metadef::TiDBTTLJobHistoryTableID,
        name: astersql_meta_metadef::TiDBTTLJobHistoryTableName,
        create_sql: metadef::CreateTiDBTTLJobHistoryTable,
    },
    TableBasicInfo {
        id: metadef::TiDBGlobalTaskTableID,
        name: astersql_meta_metadef::TiDBGlobalTaskTableName,
        create_sql: metadef::CreateTiDBGlobalTaskTable,
    },
    TableBasicInfo {
        id: metadef::TiDBGlobalTaskHistoryTableID,
        name: astersql_meta_metadef::TiDBGlobalTaskHistoryTableName,
        create_sql: metadef::CreateTiDBGlobalTaskHistoryTable,
    },
    TableBasicInfo {
        id: metadef::TiDBImportJobsTableID,
        name: astersql_meta_metadef::TiDBImportJobsTableName,
        create_sql: metadef::CreateTiDBImportJobsTable,
    },
    TableBasicInfo {
        id: metadef::TiDBRunawayWatchTableID,
        name: astersql_meta_metadef::TiDBRunawayWatchTableName,
        create_sql: metadef::CreateTiDBRunawayWatchTable,
    },
    TableBasicInfo {
        id: metadef::TiDBRunawayQueriesTableID,
        name: astersql_meta_metadef::TiDBRunawayQueriesTableName,
        create_sql: metadef::CreateTiDBRunawayQueriesTable,
    },
    TableBasicInfo {
        id: metadef::TiDBTimersTableID,
        name: astersql_meta_metadef::TiDBTimersTableName,
        create_sql: metadef::CreateTiDBTimersTable,
    },
    TableBasicInfo {
        id: metadef::TiDBRunawayWatchDoneTableID,
        name: astersql_meta_metadef::TiDBRunawayWatchDoneTableName,
        create_sql: metadef::CreateTiDBRunawayWatchDoneTable,
    },
    TableBasicInfo {
        id: metadef::DistFrameworkMetaTableID,
        name: astersql_meta_metadef::DistFrameworkMetaTableName,
        create_sql: metadef::CreateDistFrameworkMetaTable,
    },
    TableBasicInfo {
        id: metadef::RequestUnitByGroupTableID,
        name: astersql_meta_metadef::RequestUnitByGroupTableName,
        create_sql: metadef::CreateRequestUnitByGroupTable,
    },
    TableBasicInfo {
        id: metadef::TiDBPITRIDMapTableID,
        name: astersql_meta_metadef::TiDBPITRIDMapTableName,
        create_sql: metadef::CreateTiDBPITRIDMapTable,
    },
    TableBasicInfo {
        id: metadef::TiDBRestoreRegistryTableID,
        name: astersql_meta_metadef::TiDBRestoreRegistryTableName,
        create_sql: metadef::CreateTiDBRestoreRegistryTable,
    },
    TableBasicInfo {
        id: metadef::IndexAdvisorResultsTableID,
        name: astersql_meta_metadef::IndexAdvisorResultsTableName,
        create_sql: metadef::CreateIndexAdvisorResultsTable,
    },
    TableBasicInfo {
        id: metadef::TiDBKernelOptionsTableID,
        name: astersql_meta_metadef::TiDBKernelOptionsTableName,
        create_sql: metadef::CreateTiDBKernelOptionsTable,
    },
    TableBasicInfo {
        id: metadef::TiDBWorkloadValuesTableID,
        name: astersql_meta_metadef::TiDBWorkloadValuesTableName,
        create_sql: metadef::CreateTiDBWorkloadValuesTable,
    },
];
const MASKING_TABLES: &[TableBasicInfo] = &[TableBasicInfo {
    id: metadef::TiDBMaskingPolicyTableID,
    name: astersql_meta_metadef::TiDBMaskingPolicyTableName,
    create_sql: metadef::CreateTiDBMaskingPolicyTable,
}];
const STORAGE_CLASS_TABLES: &[TableBasicInfo] = &[TableBasicInfo {
    id: metadef::TiDBStorageClassTransitionHistoryTableID,
    name: astersql_meta_metadef::TiDBStorageClassTransitionHistoryTableName,
    create_sql: metadef::CreateTiDBStorageClassTransitionHistoryTable,
}];
const MVIEW_TABLES: &[TableBasicInfo] = &[
    TableBasicInfo {
        id: metadef::TiDBMViewRefreshInfoTableID,
        name: astersql_meta_metadef::TiDBMViewRefreshInfoTableName,
        create_sql: metadef::CreateTiDBMViewRefreshInfoTable,
    },
    TableBasicInfo {
        id: metadef::TiDBMLogPurgeInfoTableID,
        name: astersql_meta_metadef::TiDBMLogPurgeInfoTableName,
        create_sql: metadef::CreateTiDBMLogPurgeInfoTable,
    },
    TableBasicInfo {
        id: metadef::TiDBMViewRefreshHistTableID,
        name: astersql_meta_metadef::TiDBMViewRefreshHistTableName,
        create_sql: metadef::CreateTiDBMViewRefreshHistTable,
    },
    TableBasicInfo {
        id: metadef::TiDBMViewRefreshAlertTableID,
        name: astersql_meta_metadef::TiDBMViewRefreshAlertTableName,
        create_sql: metadef::CreateTiDBMViewRefreshAlertTable,
    },
    TableBasicInfo {
        id: metadef::TiDBMLogPurgeHistTableID,
        name: astersql_meta_metadef::TiDBMLogPurgeHistTableName,
        create_sql: metadef::CreateTiDBMLogPurgeHistTable,
    },
];
const BASE_DATABASES: &[DatabaseBasicInfo] = &[
    DatabaseBasicInfo {
        id: metadef::SystemDatabaseID,
        name: "mysql",
        tables: BASE_TABLES,
    },
    DatabaseBasicInfo {
        id: metadef::SysDatabaseID,
        name: "sys",
        tables: &[],
    },
];
const MASKING_DATABASES: &[DatabaseBasicInfo] = &[DatabaseBasicInfo {
    id: metadef::SystemDatabaseID,
    name: "mysql",
    tables: MASKING_TABLES,
}];
const STORAGE_CLASS_DATABASES: &[DatabaseBasicInfo] = &[DatabaseBasicInfo {
    id: metadef::SystemDatabaseID,
    name: "mysql",
    tables: STORAGE_CLASS_TABLES,
}];
const MVIEW_DATABASES: &[DatabaseBasicInfo] = &[DatabaseBasicInfo {
    id: metadef::SystemDatabaseID,
    name: "mysql",
    tables: MVIEW_TABLES,
}];
pub const systemDatabases: &[DatabaseBasicInfo] = BASE_DATABASES;
pub const versionedBootstrapSchemas: &[versionedBootstrapSchema] = &[
    versionedBootstrapSchema {
        version: 1,
        databases: BASE_DATABASES,
        nextgen_only: false,
    },
    versionedBootstrapSchema {
        version: 2,
        databases: MASKING_DATABASES,
        nextgen_only: false,
    },
    versionedBootstrapSchema {
        version: 3,
        databases: STORAGE_CLASS_DATABASES,
        nextgen_only: true,
    },
    versionedBootstrapSchema {
        version: 4,
        databases: MVIEW_DATABASES,
        nextgen_only: false,
    },
    versionedBootstrapSchema {
        version: astersql_meta::NextGenBootTableVersion::MaterializedViewRefreshSource as i32,
        databases: &[DatabaseBasicInfo {
            id: metadef::SystemDatabaseID,
            name: "mysql",
            tables: &[TableBasicInfo {
                id: metadef::TiDBMViewFastRefreshSourceInfoTableID,
                name: metadef::TiDBMViewFastRefreshSourceInfoTableName,
                create_sql: metadef::CreateTiDBMViewFastRefreshSourceInfoTable,
            }],
        }],
        nextgen_only: false,
    },
];

/// 用于约束检查的系统表属性摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemTableInfo {
    /// 是否为分区表（系统表禁止分区）。
    pub partitioned: bool,
    /// 是否使用分离自增（AUTO_ID_CACHE=1，系统表禁止）。
    pub separate_auto_increment: bool,
}

/// Transaction-scoped schema bootstrap operations shared by production and tests.
pub trait BootstrapSchemaRuntime {
    type Error;
    fn nextgen_schema_version(&mut self) -> Result<i32, Self::Error>;
    fn create_system_database(&mut self, database: DatabaseBasicInfo) -> Result<(), Self::Error>;
    fn create_and_split_system_table(
        &mut self,
        database_id: i64,
        table: TableBasicInfo,
    ) -> Result<(), Self::Error>;
    fn set_nextgen_schema_version(&mut self, version: i32) -> Result<(), Self::Error>;
}
impl<T: BootstrapRuntime> BootstrapSchemaRuntime for T {
    type Error = T::Error;
    fn nextgen_schema_version(&mut self) -> Result<i32, Self::Error> {
        BootstrapRuntime::nextgen_schema_version(self)
    }
    fn create_system_database(&mut self, database: DatabaseBasicInfo) -> Result<(), Self::Error> {
        BootstrapRuntime::create_system_database(self, database)
    }
    fn create_and_split_system_table(
        &mut self,
        database_id: i64,
        table: TableBasicInfo,
    ) -> Result<(), Self::Error> {
        BootstrapRuntime::create_and_split_system_table(self, database_id, table)
    }
    fn set_nextgen_schema_version(&mut self, version: i32) -> Result<(), Self::Error> {
        BootstrapRuntime::set_nextgen_schema_version(self, version)
    }
}

/// Bootstrap 所需的运行时依赖（DDL Owner、内部 SQL、系统表创建等）。
pub trait BootstrapRuntime {
    type Error;
    type LockGuard;

    /// 当前节点是否为 DDL Owner（负责集群级 DDL 的领导者）。
    fn is_ddl_owner(&mut self) -> Result<bool, Self::Error>;
    /// 对已 bootstrap 集群执行版本升级。
    fn upgrade_with_mdl_migration(
        &mut self,
        _migration: crate::upgrade_run::LegacyMDLMigration,
    ) -> Result<(), Self::Error>;
    /// 休眠指定时长（非 Owner 等待 Owner 完成初始化）。
    fn sleep(&mut self, duration: Duration);
    /// 切换到系统库；若不存在返回 false。
    fn use_system_database(&mut self) -> Result<bool, Self::Error>;
    /// 读取 mysql.tidb 中的变量值。
    fn read_tidb_variable(&mut self, name: &str) -> Result<Option<String>, Self::Error>;
    /// 提交当前事务。
    fn commit_transaction(&mut self) -> Result<(), Self::Error>;
    /// 在超时内执行内部 SQL。
    fn execute_internal(
        &mut self,
        sql: &str,
        args: &[SqlValue],
        timeout: Duration,
    ) -> Result<(), Self::Error>;
    /// 查询全局变量当前值。
    fn query_global_variable(&mut self, name: &str) -> Result<Option<String>, Self::Error>;
    /// 获取分布式 Owner 锁。
    fn acquire_distributed_lock(&mut self, key: &str) -> Result<Self::LockGuard, Self::Error>;
    /// 读取 next-gen schema 版本。
    fn nextgen_schema_version(&mut self) -> Result<i32, Self::Error>;
    /// 创建系统库。
    fn create_system_database(&mut self, database: DatabaseBasicInfo) -> Result<(), Self::Error>;
    /// 创建系统表并做 Region 预分裂。
    fn create_and_split_system_table(
        &mut self,
        database_id: i64,
        table: TableBasicInfo,
    ) -> Result<(), Self::Error>;
    /// 更新 next-gen schema 版本。
    fn set_nextgen_schema_version(&mut self, version: i32) -> Result<(), Self::Error>;
    /// 是否为经典内核（相对 next-gen）。
    fn classic_kernel(&mut self) -> bool;
    /// 插入内置 SQL Bind 信息。
    fn insert_builtin_bind_info(&mut self) -> Result<(), Self::Error>;
    /// 读取可选的初始化 SQL 文件内容。
    fn initialize_sql_file(&mut self) -> Result<Option<String>, Self::Error>;
    /// 解析 SQL 文本为语句列表。
    fn parse_sql(&mut self, sql: &str) -> Result<Vec<String>, Self::Error>;
    /// 执行单条语句。
    fn execute_statement(&mut self, statement: &str) -> Result<(), Self::Error>;
    /// 安全模式下 bootstrap root 用户名（auth_socket）。
    fn secure_bootstrap_user(&mut self) -> Result<Option<String>, Self::Error>;
    /// 枚举应写入的全局系统变量默认值。
    fn global_system_variables(&mut self) -> Result<Vec<(String, String)>, Self::Error>;
    /// 当前代码期望的 bootstrap 版本号。
    fn current_bootstrap_version(&mut self) -> i64;
    /// 首次 bootstrap 时是否启用新排序规则。
    fn new_collation_enabled_on_first_bootstrap(&mut self) -> bool;
    /// 写入系统时区。
    fn write_system_timezone(&mut self) -> Result<(), Self::Error>;
    /// 写入新排序规则参数。
    fn write_new_collation_parameter(&mut self, enabled: bool) -> Result<(), Self::Error>;
    /// 写入语句摘要相关变量。
    fn write_statement_summary_variables(&mut self) -> Result<(), Self::Error>;
    /// 写入 DDL 表版本。
    fn write_ddl_table_version(&mut self) -> Result<(), Self::Error>;
    /// 写入集群 ID。
    fn write_cluster_id(&mut self) -> Result<(), Self::Error>;
    /// 计算 SHA1（用于旧密码升级）。
    fn sha1(&mut self, bytes: &[u8]) -> [u8; 20];
    /// 重建所有分区值映射与有序结构。
    fn rebuild_partition_maps(&mut self) -> Result<(), Self::Error>;
}

/// 测试中关闭 bootstrap SQL 文件执行开关。
pub fn DisableRunBootstrapSQLFileInTest() {
    runBootstrapSQLFile.store(false, Ordering::SeqCst);
}

/// 集群 bootstrap 入口：已初始化则 upgrade，否则由 DDL Owner 执行 DDL/DML 初始化。
pub fn bootstrap<R: BootstrapRuntime>(runtime: &mut R) -> Result<(), BootstrapError<R::Error>> {
    loop {
        if checkBootstrapped(runtime)? {
            runtime.upgrade_with_mdl_migration(crate::upgrade_run::LegacyMDLMigration::Skip)?;
            return Ok(());
        }
        // 仅 DDL Owner 执行实际初始化；非 Owner 短暂等待后重试。
        if runtime.is_ddl_owner()? {
            doDDLWorks(runtime)?;
            doDMLWorks(runtime)?;
            runBootstrapSQLFile.store(true, Ordering::SeqCst);
            return Ok(());
        }
        runtime.sleep(Duration::from_millis(200));
    }
}

/// 检查 mysql.tidb 中 bootstrapped 标志是否为 True。
pub fn checkBootstrapped<R: BootstrapRuntime>(
    runtime: &mut R,
) -> Result<bool, BootstrapError<R::Error>> {
    if !runtime.use_system_database()? {
        return Ok(false);
    }
    let (value, is_null) = getTiDBVar(runtime, bootstrappedVar)?;
    let bootstrapped = !is_null && value == varTrue;
    if bootstrapped {
        runtime.commit_transaction()?;
    }
    Ok(bootstrapped)
}

/// 读取 mysql.tidb 变量；缺失时返回空串与 is_null=true。
pub fn getTiDBVar<R: BootstrapRuntime>(
    runtime: &mut R,
    name: &str,
) -> Result<(String, bool), BootstrapError<R::Error>> {
    match runtime.read_tidb_variable(name)? {
        Some(value) => Ok((value, false)),
        None => Ok((String::new(), true)),
    }
}

/// 获取分布式 bootstrap/DDL Owner 锁。
pub fn acquireLock<R: BootstrapRuntime>(
    runtime: &mut R,
) -> Result<R::LockGuard, BootstrapError<R::Error>> {
    runtime
        .acquire_distributed_lock(bootstrapOwnerKey)
        .map_err(Into::into)
}

/// 若全局变量不存在则插入默认值。
pub fn initGlobalVariableIfNotExists<R: BootstrapRuntime>(
    runtime: &mut R,
    name: &str,
    value: SqlValue,
) -> Result<(), BootstrapError<R::Error>> {
    if runtime.query_global_variable(name)?.is_none() {
        mustExecute(
            runtime,
            "INSERT HIGH_PRIORITY IGNORE INTO mysql.global_variables VALUES (?, ?)",
            &[SqlValue::String(name.to_owned()), value],
        )?;
    }
    Ok(())
}

/// 写入默认 OOM 动作为 log，保证兼容性。
pub fn writeOOMAction<R: BootstrapRuntime>(
    runtime: &mut R,
) -> Result<(), BootstrapError<R::Error>> {
    mustExecute(
        runtime,
        "INSERT INTO mysql.tidb VALUES (?, ?, ?) ON DUPLICATE KEY UPDATE VARIABLE_VALUE=?",
        &[
            SqlValue::String(tidbDefOOMAction.to_owned()),
            SqlValue::String("log".to_owned()),
            SqlValue::String("oom-action compatibility value".to_owned()),
            SqlValue::String("log".to_owned()),
        ],
    )
}

/// 将当前 bootstrap 版本号写入 mysql.tidb。
pub fn updateBootstrapVer<R: BootstrapRuntime>(
    runtime: &mut R,
) -> Result<(), BootstrapError<R::Error>> {
    let version = runtime.current_bootstrap_version();
    mustExecute(
        runtime,
        "INSERT INTO mysql.tidb VALUES (?, ?, 'TiDB bootstrap version.') ON DUPLICATE KEY UPDATE VARIABLE_VALUE=?",
        &[
            SqlValue::String(tidbServerVersionVar.to_owned()),
            SqlValue::Integer(version),
            SqlValue::Integer(version),
        ],
    )
}

/// 读取已存储的 bootstrap 版本；缺失视为 0。
pub fn getBootstrapVersion<R: BootstrapRuntime>(
    runtime: &mut R,
) -> Result<i64, BootstrapError<R::Error>> {
    let (value, is_null) = getTiDBVar(runtime, tidbServerVersionVar)?;
    if is_null {
        return Ok(0);
    }
    value
        .parse()
        .map_err(|_| BootstrapError::InvalidBootstrapVersion(value))
}

pub(crate) fn legacy_mysql_id(meta: &astersql_meta::TransactionMutator<'_>) -> Result<i64, String> {
    astersql_meta::get_legacy_system_db_id(|id| {
        meta.get_database(id)
            .map(|db| db.filter(|db| db.Name.L == "mysql").map(|db| db.ID))
    })
}

/// Read all three markers in the same transaction before applying any schema version.
pub(crate) fn checkBootstrapSchemaDeployment(
    txn: &mut dyn astersql_kv::Transaction,
    mode: astersql_config_deploymode::Mode,
) -> Result<bool, String> {
    let system =
        astersql_meta::TransactionMutator::new(txn).get_database(metadef::SystemDatabaseID)?;
    let version = astersql_kv::GetInt64(
        &astersql_kv::Context::default(),
        txn,
        &astersql_meta::transaction_meta_string_key(b"BootstrapKey"),
    )
    .map_err(|e| e.to_string())?;
    let meta = astersql_meta::TransactionMutator::new(txn);
    let legacy = legacy_mysql_id(&meta)?;
    if system.is_none() && version > 0 && mode != astersql_config_deploymode::Starter {
        return Err(format!(
            "the cluster is already bootstrapped with a non-NextGen binary; please start with starter deployment mode (deploy-mode=\"starter\"); bootstrap version is {version}, configured deploy-mode is {:?}",
            mode.String()
        ));
    }
    if legacy != 0 {
        if let Some(db) = &system {
            return Err(format!(
                "both reserved-ID and legacy-ID mysql databases exist: reserved ID {}, legacy ID {legacy}; resolve the mixed system schema layout before starting NextGen TiDB",
                db.ID
            ));
        }
        if version == 0 {
            return Err(format!(
                "interrupted Classic bootstrap detected: mysql database has legacy ID {legacy} but bootstrap version is 0; complete Classic bootstrap before starting NextGen TiDB"
            ));
        }
    }
    Ok(system.is_none() && version > 0)
}

/// 按 versionedBootstrapSchemas 增量创建尚未应用的系统库表。
pub(crate) fn applyNextGenSchemaVersions<R: BootstrapSchemaRuntime>(
    runtime: &mut R,
) -> Result<(), BootstrapError<R::Error>> {
    let current = runtime.nextgen_schema_version()?;
    let mut largest = current;
    for schema in versionedBootstrapSchemas {
        // 已应用过的版本跳过。
        if current >= schema.version {
            continue;
        }
        for database in schema.databases {
            runtime.create_system_database(*database)?;
            for table in database.tables {
                runtime.create_and_split_system_table(database.id, *table)?;
            }
        }
        largest = largest.max(schema.version);
    }
    if largest > current {
        runtime.set_nextgen_schema_version(largest)?;
    }
    Ok(())
}

/// 首次 bootstrap 的 DDL 部分：建库建表、内置 bind、视图与默认资源组。
pub fn doDDLWorks<R: BootstrapRuntime>(runtime: &mut R) -> Result<(), BootstrapError<R::Error>> {
    if runtime.classic_kernel() {
        for database in systemDatabases {
            mustExecute(
                runtime,
                "CREATE DATABASE IF NOT EXISTS ?",
                &[SqlValue::String(database.name.to_owned())],
            )?;
        }
        for schema in versionedBootstrapSchemas {
            if schema.nextgen_only {
                continue;
            }
            for database in schema.databases {
                for table in database.tables {
                    mustExecute(runtime, table.create_sql, &[])?;
                }
            }
        }
    }
    runtime.insert_builtin_bind_info()?;
    mustExecute(runtime, "CREATE VIEW mysql.tidb_mdl_view", &[])?;
    mustExecute(runtime, "CREATE VIEW sys.schema_unused_indexes", &[])?;
    mustExecute(runtime, "CREATE DATABASE IF NOT EXISTS test", &[])?;
    mustExecute(
        runtime,
        "ALTER RESOURCE GROUP default BACKGROUND=(TASK_TYPES='stats')",
        &[],
    )
}

/// 校验系统表不得分区、不得使用 AUTO_ID_CACHE=1。
pub fn checkSystemTableConstraint<E>(table: &SystemTableInfo) -> Result<(), BootstrapError<E>> {
    if table.partitioned {
        return Err(BootstrapError::InvalidSystemTable(
            "system table should not be partitioned table",
        ));
    }
    if table.separate_auto_increment {
        return Err(BootstrapError::InvalidSystemTable(
            "system table should not use AUTO_ID_CACHE=1",
        ));
    }
    Ok(())
}

/// 若配置了初始化 SQL 文件则解析并逐条执行。
pub fn doBootstrapSQLFile<R: BootstrapRuntime>(
    runtime: &mut R,
) -> Result<(), BootstrapError<R::Error>> {
    let Some(contents) = runtime.initialize_sql_file()? else {
        return Ok(());
    };
    for statement in runtime.parse_sql(&contents)? {
        // Go treats parse/read failures as bootstrap failures, but an error from
        // one parsed statement is logged and ignored so later statements still
        // run. The runtime boundary has no logger, so preserve the control flow
        // and leave statement-level diagnostics to the runtime implementation.
        let _ = runtime.execute_statement(&statement);
    }
    Ok(())
}

/// 首次 bootstrap 的 DML 部分：root 用户、全局变量、标志与元信息写入。
pub fn doDMLWorks<R: BootstrapRuntime>(runtime: &mut R) -> Result<(), BootstrapError<R::Error>> {
    mustExecute(runtime, "BEGIN", &[])?;
    // 安全 bootstrap 使用 auth_socket；否则创建任意主机可连的空密码 root。
    match runtime.secure_bootstrap_user()? {
        Some(username) => mustExecute(
            runtime,
            r#"INSERT HIGH_PRIORITY INTO mysql.user (Host,User,authentication_string,plugin,Select_priv,Insert_priv,Update_priv,Delete_priv,Create_priv,Drop_priv,Process_priv,Grant_priv,References_priv,Alter_priv,Show_db_priv,Super_priv,Create_tmp_table_priv,Lock_tables_priv,Execute_priv,Create_view_priv,Show_view_priv,Create_routine_priv,Alter_routine_priv,Index_priv,Create_user_priv,Event_priv,Repl_slave_priv,Repl_client_priv,Trigger_priv,Create_role_priv,Drop_role_priv,Account_locked,Shutdown_priv,Reload_priv,FILE_priv,Config_priv,Create_Tablespace_Priv,User_attributes,Token_issuer) VALUES ('localhost','root',?,'auth_socket','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','N','Y','Y','Y','Y','Y',NULL,'')"#,
            &[SqlValue::String(username)],
        )?,
        None => mustExecute(
            runtime,
            r#"INSERT HIGH_PRIORITY INTO mysql.user (Host,User,authentication_string,plugin,Select_priv,Insert_priv,Update_priv,Delete_priv,Create_priv,Drop_priv,Process_priv,Grant_priv,References_priv,Alter_priv,Show_db_priv,Super_priv,Create_tmp_table_priv,Lock_tables_priv,Execute_priv,Create_view_priv,Show_view_priv,Create_routine_priv,Alter_routine_priv,Index_priv,Create_user_priv,Event_priv,Repl_slave_priv,Repl_client_priv,Trigger_priv,Create_role_priv,Drop_role_priv,Account_locked,Shutdown_priv,Reload_priv,FILE_priv,Config_priv,Create_Tablespace_Priv,User_attributes,Token_issuer) VALUES ('%','root','','mysql_native_password','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','Y','N','Y','Y','Y','Y','Y',NULL,'')"#,
            &[],
        )?,
    }

    for (name, value) in runtime.global_system_variables()? {
        mustExecute(
            runtime,
            "INSERT INTO mysql.global_variables VALUES (?, ?)",
            &[SqlValue::String(name), SqlValue::String(value)],
        )?;
    }
    mustExecute(
        runtime,
        "UPSERT mysql.tidb bootstrap flag",
        &[SqlValue::String(varTrue.to_owned())],
    )?;
    let version = runtime.current_bootstrap_version();
    mustExecute(
        runtime,
        "INSERT mysql.tidb bootstrap version",
        &[SqlValue::Integer(version)],
    )?;
    runtime.write_system_timezone()?;
    let collation = runtime.new_collation_enabled_on_first_bootstrap();
    runtime.write_new_collation_parameter(collation)?;
    runtime.write_statement_summary_variables()?;
    runtime.write_ddl_table_version()?;
    runtime.write_cluster_id()?;

    // 提交失败时短暂等待并复查是否已被其他节点完成 bootstrap。
    if let Err(commit_error) = runtime.commit_transaction() {
        runtime.sleep(Duration::from_secs(1));
        if checkBootstrapped(runtime)? {
            return Ok(());
        }
        return Err(BootstrapError::External(commit_error));
    }
    Ok(())
}

/// 以内部超时执行 SQL，失败则包装为 BootstrapError。
pub fn mustExecute<R: BootstrapRuntime>(
    runtime: &mut R,
    sql: &str,
    args: &[SqlValue],
) -> Result<(), BootstrapError<R::Error>> {
    runtime
        .execute_internal(sql, args, internalSQLTimeout)
        .map_err(Into::into)
}

/// 将旧版十六进制密码升级为 MySQL native password（`*SHA1`）格式。
pub fn oldPasswordUpgrade<R: BootstrapRuntime>(
    runtime: &mut R,
    password: &str,
) -> Result<String, BootstrapError<R::Error>> {
    let decoded = decode_hex(password).ok_or(BootstrapError::InvalidPasswordHex)?;
    let hash = runtime.sha1(&decoded);
    let encoded = hash
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<String>();
    Ok(format!("*{encoded}"))
}

/// 将偶长度十六进制字符串解码为字节；奇数长度返回 None。
fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let text = std::str::from_utf8(pair).ok()?;
            u8::from_str_radix(text, 16).ok()
        })
        .collect()
}

/// 重建全部表的分区值映射与有序结构（升级后一致性修复）。
pub fn rebuildAllPartitionValueMapAndSorted<R: BootstrapRuntime>(
    runtime: &mut R,
) -> Result<(), BootstrapError<R::Error>> {
    runtime.rebuild_partition_maps().map_err(Into::into)
}
