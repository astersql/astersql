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

//! Session planning contexts, statistics sync-load, and prepared-plan lifecycle.

use super::*;

struct SessionPlanColumnIDAllocator(Arc<astersql_sessionctx_variable::session::SessionVars>);

impl astersql_expression_exprctx::PlanColumnIDAllocator for SessionPlanColumnIDAllocator {
    fn AllocPlanColumnID(&self) -> i64 {
        self.0.AllocPlanColumnID()
    }

    fn GetLastPlanColumnID(&self) -> i64 {
        self.0.PlanColumnID.load(Ordering::SeqCst)
    }
}

struct SessionPlanContext {
    plan_id: AtomicI32,
    ignore_explain_id_suffix: bool,
    variables: Arc<astersql_sessionctx_variable::session::SessionVars>,
    expression: astersql_expression_exprstatic::ExprContext,
    build_pb: astersql_planner_core_base::BuildPBContext,
    ranger: astersql_planner_core_base::RangerContext<'static>,
    builtin_usage: astersql_planner_core_base::BuiltinFunctionUsageCounter,
    stats_load_waiter: Option<Arc<dyn astersql_planner_core_base::StatsLoadWaiter>>,
    prepared_marker_offsets: Vec<usize>,
}

/// 规划阶段只需要探测 TiKV 的表达式签名能力；真正发送请求仍使用 Storage Client。
struct SessionPushdownCapabilityClient;

impl kv::Client for SessionPushdownCapabilityClient {
    fn Send(
        &self,
        _ctx: &kv::Context,
        _req: &kv::Request,
        _vars: &dyn Any,
        _option: &kv::ClientSendOption,
    ) -> Option<Box<dyn kv::Response>> {
        panic!("planning capability client never sends requests")
    }

    fn IsRequestTypeSupported(&self, request_type: i64, sub_type: i64) -> bool {
        kv::RequestTypeSupportedChecker.IsRequestTypeSupported(request_type, sub_type)
    }
}

/// 将 Domain 统计句柄适配为同步加载所需的缓存、表信息与存储接口。
struct DomainStatsSyncLoadHandle {
    handle:
        Arc<Mutex<astersql_statistics_handle::Handle<astersql_domain::domain::DomainStatsBackend>>>,
    domain: Option<std::sync::Weak<astersql_domain::Domain>>,
}

impl DomainStatsSyncLoadHandle {
    fn loader(self: Arc<Self>, queue_size: usize) -> astersql_statistics_handle_syncload::Loader {
        let lease = self
            .handle
            .lock()
            .expect("domain stats handle lock poisoned")
            .lease_getter();
        astersql_statistics_handle_syncload::NewLoader(
            self.clone(),
            lease,
            self.clone(),
            self,
            queue_size,
        )
    }

    fn histogram_from_column(
        column: &astersql_statistics_handle::ColumnStats,
    ) -> astersql_statistics_handle_syncload::Histogram {
        astersql_statistics_handle_syncload::Histogram {
            ndv: column.ndv,
            null_count: column.null_count,
            total_column_size: column.total_column_size,
            correlation_bits: column.correlation.to_bits(),
            last_update_version: column.version,
            buckets: column
                .buckets
                .iter()
                .map(|bucket| {
                    (
                        bucket.lower.clone(),
                        bucket.upper.clone(),
                        u64::try_from(bucket.count).unwrap_or_default(),
                    )
                })
                .collect(),
        }
    }

    fn histogram_from_index(
        index: &astersql_statistics_handle::IndexStats,
    ) -> astersql_statistics_handle_syncload::Histogram {
        astersql_statistics_handle_syncload::Histogram {
            ndv: index.ndv,
            null_count: index.null_count,
            correlation_bits: index.correlation.to_bits(),
            last_update_version: index.version,
            buckets: index
                .buckets
                .iter()
                .map(|bucket| {
                    (
                        bucket.lower.clone(),
                        bucket.upper.clone(),
                        u64::try_from(bucket.count).unwrap_or_default(),
                    )
                })
                .collect(),
            ..Default::default()
        }
    }
}

impl astersql_statistics_handle_syncload::StatsStorage for DomainStatsSyncLoadHandle {
    fn HistMetaFromStorageWithHighPriority(
        &self,
        item: astersql_statistics_handle_syncload::TableItemID,
        _column_info: Option<&astersql_statistics_handle_syncload::ColumnInfo>,
    ) -> astersql_statistics_handle_syncload::Result<
        Option<(astersql_statistics_handle_syncload::Histogram, i64)>,
    > {
        astersql_testkit_testfailpoint::inject("astersql/session/statsSyncLoadBeforeRead");
        let persisted = self
            .domain
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .and_then(|domain| domain.persisted_table_stats(item.TableID));
        let handle = self
            .handle
            .lock()
            .map_err(|_| astersql_statistics_handle_syncload::Error::Poisoned)?;
        let Some(table) = persisted
            .as_ref()
            .or_else(|| handle.stats_meta(item.TableID))
        else {
            return Ok(None);
        };
        if item.IsIndex {
            Ok(table
                .indexes
                .get(&item.ID)
                .map(|index| (Self::histogram_from_index(index), index.stats_version)))
        } else {
            Ok(table
                .columns
                .get(&item.ID)
                .map(|column| (Self::histogram_from_column(column), column.stats_version)))
        }
    }

    fn HistogramFromStorageWithHighPriority(
        &self,
        item: astersql_statistics_handle_syncload::TableItemID,
        column_info: Option<&astersql_statistics_handle_syncload::ColumnInfo>,
        _metadata: &astersql_statistics_handle_syncload::Histogram,
    ) -> astersql_statistics_handle_syncload::Result<astersql_statistics_handle_syncload::Histogram>
    {
        self.HistMetaFromStorageWithHighPriority(item, column_info)?
            .map(|(histogram, _)| histogram)
            .ok_or(astersql_statistics_handle_syncload::Error::HistogramMetaNotFound)
    }

    fn CMSketchAndTopNFromStorageWithHighPriority(
        &self,
        item: astersql_statistics_handle_syncload::TableItemID,
        _stats_version: i64,
    ) -> astersql_statistics_handle_syncload::Result<(
        Option<astersql_statistics_handle_syncload::CmsSketch>,
        Option<astersql_statistics_handle_syncload::TopN>,
    )> {
        let persisted = self
            .domain
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .and_then(|domain| domain.persisted_table_stats(item.TableID));
        let handle = self
            .handle
            .lock()
            .map_err(|_| astersql_statistics_handle_syncload::Error::Poisoned)?;
        let table = persisted
            .as_ref()
            .or_else(|| handle.stats_meta(item.TableID));
        let values = if item.IsIndex {
            table
                .and_then(|table| table.indexes.get(&item.ID))
                .map(|index| index.top_n.clone())
        } else {
            table
                .and_then(|table| table.columns.get(&item.ID))
                .map(|column| column.top_n.clone())
        };
        Ok((
            None,
            values.map(|values| astersql_statistics_handle_syncload::TopN { values }),
        ))
    }
}

impl astersql_statistics_handle_syncload::StatsCache for DomainStatsSyncLoadHandle {
    fn Get(&self, table_id: i64) -> Option<astersql_statistics_handle_syncload::TableStats> {
        let handle = self.handle.lock().ok()?;
        let table = handle.stats_meta(table_id)?;
        let columns = table
            .columns
            .iter()
            .map(|(id, column)| {
                (
                    *id,
                    astersql_statistics_handle_syncload::Column {
                        physical_id: table_id,
                        histogram: Self::histogram_from_column(column),
                        info: astersql_statistics_handle_syncload::ColumnInfo {
                            id: *id,
                            field_type: column.field_type.to_string(),
                            primary_key: false,
                        },
                        cms: None,
                        top_n: Some(astersql_statistics_handle_syncload::TopN {
                            values: column.top_n.clone(),
                        }),
                        is_handle: false,
                        stats_version: column.stats_version,
                        loaded_status: if column.loaded_or_evicted {
                            astersql_statistics_handle_syncload::LoadedStatus::Full
                        } else {
                            astersql_statistics_handle_syncload::LoadedStatus::Evicted
                        },
                    },
                )
            })
            .collect();
        let indices = table
            .indexes
            .iter()
            .map(|(id, index)| {
                (
                    *id,
                    astersql_statistics_handle_syncload::Index {
                        physical_id: table_id,
                        histogram: Self::histogram_from_index(index),
                        info: astersql_statistics_handle_syncload::IndexInfo { id: *id },
                        cms: None,
                        top_n: Some(astersql_statistics_handle_syncload::TopN {
                            values: index.top_n.clone(),
                        }),
                        stats_version: index.stats_version,
                        loaded_status: if index.fully_loaded {
                            astersql_statistics_handle_syncload::LoadedStatus::Full
                        } else {
                            astersql_statistics_handle_syncload::LoadedStatus::Evicted
                        },
                    },
                )
            })
            .collect();
        Some(astersql_statistics_handle_syncload::TableStats {
            columns,
            indices,
            analyzed_columns: table
                .columns
                .iter()
                .filter_map(|(id, column)| column.analyzed_or_synthesized.then_some(*id))
                .collect(),
            column_exists: table.columns.keys().map(|id| (*id, true)).collect(),
            index_exists: table.indexes.keys().map(|id| (*id, true)).collect(),
            stats_version: i32::try_from(table.stats_version).unwrap_or_default(),
        })
    }

    fn UpdateStatsCache(
        &self,
        table_id: i64,
        table: astersql_statistics_handle_syncload::TableStats,
    ) -> astersql_statistics_handle_syncload::Result<()> {
        let mut handle = self
            .handle
            .lock()
            .map_err(|_| astersql_statistics_handle_syncload::Error::Poisoned)?;
        let mut cached = handle.stats_meta(table_id).cloned().unwrap_or_else(|| {
            astersql_statistics_handle::TableStats {
                physical_id: table_id,
                initialized: true,
                ..Default::default()
            }
        });
        for (id, column) in table.columns {
            let cached_column = cached.columns.entry(id).or_default();
            cached_column.analyzed_or_synthesized = table.analyzed_columns.contains(&id);
            cached_column.stats_version = column.stats_version;
            cached_column.ndv = column.histogram.ndv;
            cached_column.null_count = column.histogram.null_count;
            cached_column.total_column_size = column.histogram.total_column_size;
            cached_column.version = column.histogram.last_update_version;
            cached_column.loaded_or_evicted =
                column.loaded_status == astersql_statistics_handle_syncload::LoadedStatus::Full;
            cached_column.correlation = f64::from_bits(column.histogram.correlation_bits);
            cached_column.top_n = column.top_n.map_or_else(Vec::new, |top_n| top_n.values);
            cached_column.buckets = column
                .histogram
                .buckets
                .into_iter()
                .map(|(lower, upper, count)| astersql_statistics_handle::Bucket {
                    count: i64::try_from(count).unwrap_or(i64::MAX),
                    repeats: 0,
                    lower,
                    upper,
                    ndv: 0,
                })
                .collect();
        }
        for (id, index) in table.indices {
            let cached_index = cached.indexes.entry(id).or_default();
            cached_index.analyzed = index.stats_version != 0;
            cached_index.stats_version = index.stats_version;
            cached_index.version = index.histogram.last_update_version;
            cached_index.ndv = index.histogram.ndv;
            cached_index.null_count = index.histogram.null_count;
            cached_index.correlation = f64::from_bits(index.histogram.correlation_bits);
            cached_index.fully_loaded =
                index.loaded_status == astersql_statistics_handle_syncload::LoadedStatus::Full;
            cached_index.top_n = index.top_n.map_or_else(Vec::new, |top_n| top_n.values);
            cached_index.buckets = index
                .histogram
                .buckets
                .into_iter()
                .map(|(lower, upper, count)| astersql_statistics_handle::Bucket {
                    count: i64::try_from(count).unwrap_or(i64::MAX),
                    repeats: 0,
                    lower,
                    upper,
                    ndv: 0,
                })
                .collect();
        }
        handle.cache_mut().put(cached);
        Ok(())
    }
}

impl astersql_statistics_handle_syncload::TableInfoGetter for DomainStatsSyncLoadHandle {
    fn TableInfoByID(
        &self,
        table_id: i64,
    ) -> Option<astersql_statistics_handle_syncload::TableInfo> {
        if let Some(domain) = &self.domain {
            let schema = domain.upgrade()?.info_cache().GetLatest()?;
            let table = schema.TableByID(table_id).or_else(|| {
                schema
                    .FindTableByPartitionID(table_id)
                    .map(|(table, _, _)| table)
            })?;
            let info = table.ModelMeta().ok()?;
            return Some(astersql_statistics_handle_syncload::TableInfo {
                pk_is_handle: info.PKIsHandle,
                columns: info
                    .Columns
                    .iter()
                    .map(|column| {
                        (
                            column.ID,
                            astersql_statistics_handle_syncload::ColumnInfo {
                                id: column.ID,
                                field_type: column.GetType().to_string(),
                                primary_key: astersql_parser_mysql::r#type::HasPriKeyFlag(
                                    column.GetFlag(),
                                ),
                            },
                        )
                    })
                    .collect(),
                indices: info
                    .Indices
                    .iter()
                    .map(|index| {
                        (
                            index.ID,
                            astersql_statistics_handle_syncload::IndexInfo { id: index.ID },
                        )
                    })
                    .collect(),
            });
        }
        // Standalone adapters have no Domain schema.
        let table = astersql_statistics_handle_syncload::StatsCache::Get(self, table_id)?;
        Some(astersql_statistics_handle_syncload::TableInfo {
            pk_is_handle: false,
            columns: table
                .columns
                .iter()
                .map(|(id, column)| (*id, column.info.clone()))
                .collect(),
            indices: table
                .indices
                .iter()
                .map(|(id, index)| (*id, index.info.clone()))
                .collect(),
        })
    }
}

/// Own worker lifetimes without retaining the Domain through the loader.
struct DomainStatsLoadWorkers {
    loader: Arc<astersql_statistics_handle_syncload::Loader>,
    exit: Arc<AtomicBool>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl Drop for DomainStatsLoadWorkers {
    fn drop(&mut self) {
        self.exit.store(true, Ordering::Release);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// 会话统计同步加载适配器，实现 StatsLoadWaiter。
pub(crate) struct SessionStatsSyncLoadAdapter {
    loader: Arc<astersql_statistics_handle_syncload::Loader>,
    consume_tasks: bool,
    _workers: Option<Arc<DomainStatsLoadWorkers>>,
}

impl SessionStatsSyncLoadAdapter {
    /// 用 Domain 统计句柄构造同步加载适配器。
    pub(crate) fn new(
        handle: Arc<
            Mutex<astersql_statistics_handle::Handle<astersql_domain::domain::DomainStatsBackend>>,
        >,
    ) -> Self {
        let handle = Arc::new(DomainStatsSyncLoadHandle {
            handle,
            domain: None,
        });
        Self {
            loader: Arc::new(handle.loader(128)),
            consume_tasks: true,
            _workers: None,
        }
    }

    /// Every context for one Domain shares its bounded queue. Weak entries do
    /// not keep a closed Domain alive; sessions retain the loader while in use.
    pub(crate) fn new_with_domain(domain: Arc<astersql_domain::Domain>) -> Self {
        type Queues = HashMap<usize, std::sync::Weak<DomainStatsLoadWorkers>>;
        static QUEUES: OnceLock<Mutex<Queues>> = OnceLock::new();
        let mut queues = QUEUES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .expect("domain statistics queue lock");
        queues.retain(|_, workers| workers.strong_count() != 0);
        let domain_id = Arc::as_ptr(&domain) as usize;
        if let Some(workers) = queues.get(&domain_id).and_then(std::sync::Weak::upgrade) {
            return Self {
                loader: Arc::clone(&workers.loader),
                consume_tasks: false,
                _workers: Some(workers),
            };
        }
        let config = astersql_config::get_global_config();
        let queue_size = usize::try_from(config.performance.stats_load_queue_size)
            .expect("statistics queue size must be nonnegative");
        let concurrency = match config.performance.stats_load_concurrency {
            0 => astersql_statistics_handle_syncload::GetSyncLoadConcurrencyByCPU(),
            value => value.max(0) as usize,
        };
        let handle = Arc::new(DomainStatsSyncLoadHandle {
            handle: domain.stats_handle(),
            domain: Some(Arc::downgrade(&domain)),
        });
        let loader = Arc::new(handle.loader(queue_size));
        let exit = Arc::new(AtomicBool::new(false));
        let mut worker_handles = Vec::with_capacity(concurrency);
        for _ in 0..concurrency {
            let loader = Arc::clone(&loader);
            let exit = Arc::clone(&exit);
            worker_handles.push(std::thread::spawn(move || loader.SubLoadWorker(&exit)));
        }
        let workers = Arc::new(DomainStatsLoadWorkers {
            loader: Arc::clone(&loader),
            exit,
            workers: worker_handles,
        });
        queues.insert(domain_id, Arc::downgrade(&workers));
        Self {
            loader,
            consume_tasks: false,
            _workers: Some(workers),
        }
    }
}

impl astersql_planner_core_base::StatsLoadWaiter for SessionStatsSyncLoadAdapter {
    fn SyncWaitStatsLoad(
        &self,
        session_vars: &astersql_sessionctx_variable::session::SessionVars,
    ) -> Result<(), String> {
        let statement_context = &session_vars.StmtCtx;
        let items = statement_context
            .StatsLoad
            .NeededItems
            .lock()
            .map_err(|_| "synchronous statistics item list is poisoned".to_owned())?
            .iter()
            .map(|value| {
                let item = astersql_sessionctx_stmtctx::cache_downcast_ref::<
                    astersql_meta_model::StatsLoadItem,
                >(value)
                .ok_or_else(|| "synchronous statistics item has an invalid type".to_owned())?;
                Ok(astersql_statistics_handle_syncload::StatsLoadItem {
                    TableItemID: astersql_statistics_handle_syncload::TableItemID {
                        TableID: item.TableItemID.TableID,
                        ID: item.TableItemID.ID,
                        IsIndex: item.TableItemID.IsIndex,
                    },
                    FullLoad: item.FullLoad,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if astersql_testkit_testfailpoint::eval_bool(
            "github.com/pingcap/tidb/pkg/statistics/handle/syncload/forceStatsSyncLoadTimeout",
        ) && !self.loader.removeHistLoadedColumns(&items).is_empty()
        {
            return Err("sync load stats timeout".to_owned());
        }
        let mut sync_context = astersql_statistics_handle_syncload::StatementContext::default();
        // Go passes the statement timeout through unchanged. In particular,
        // zero is an intentional immediate timeout, not a request to fall back
        // to the session default.
        let timeout = statement_context.StatsLoad.Timeout;
        if astersql_testkit_testfailpoint::eval_bool(
            "github.com/pingcap/tidb/pkg/planner/core/assertSyncWaitFailed",
        ) {
            assert_eq!(
                timeout,
                Duration::from_millis(1),
                "syncWait should be 1(ms)"
            );
        }
        self.loader
            .SendLoadRequests(&mut sync_context, &items, timeout)
            .map_err(|error| error.to_string())?;
        astersql_testkit_testfailpoint::inject("astersql/session/statsSyncLoadRequestsSent");
        // The handle-only adapter drives tasks locally; Domain queues use their
        // configured workers so singleflight followers never drain an empty queue.
        let work_items = sync_context.StatsLoad.NeededItems.len();
        let exit = AtomicBool::new(false);
        for _ in 0..if self.consume_tasks { work_items } else { 0 } {
            self.loader
                .HandleOneTask(None, &exit)
                .map_err(|error| error.to_string())?;
        }
        self.loader
            .SyncWaitStatsLoad(&mut sync_context)
            .map_err(|error| error.to_string())
    }
}

/// 为优化器提供会话 KV 表行数估计的数据源。
pub(crate) struct SessionKVDataSourceProvider {
    pub(crate) row_count: f64,
    pub(crate) stats_version: u64,
}

fn populate_session_data_source(
    plan_ctx: &astersql_planner_core_base::ContextRef,
    table_name: &ast::TableName,
    source: &mut astersql_planner_core_operator_logicalop::DataSource,
    row_count: f64,
    stats_version: u64,
    column_ndvs: &HashMap<i64, f64>,
) -> Result<(), astersql_expression::Error> {
    source.TableStats.RowCount = row_count;
    source.TableStats.StatsVersion = stats_version;
    source.TableStats.ColNDVs = source
        .Schema()
        .Columns
        .iter()
        .map(|column| {
            (
                column.UniqueID,
                column_ndvs.get(&column.ID).copied().map_or_else(
                    || {
                        if stats_version == 0 {
                            row_count * 0.8
                        } else {
                            row_count
                        }
                    },
                    |ndv| ndv.max(0.0),
                ),
            )
        })
        .collect();
    let forced_indexes = table_name
        .IndexHints
        .iter()
        .filter(|hint| {
            matches!(
                hint.HintType,
                ast::IndexHintType::Use | ast::IndexHintType::Force
            )
        })
        .flat_map(|hint| hint.IndexNames.iter().map(|name| name.L.clone()))
        .collect::<Vec<_>>();
    let mut paths = source
        .TableInfo
        .Indices
        .iter()
        .filter(|index| forced_indexes.is_empty() || forced_indexes.contains(&index.Name.L))
        .map(|index| astersql_planner_util::AccessPath {
            Index: Some(index.Clone()),
            CountAfterAccess: row_count,
            MinCountAfterAccess: row_count,
            MaxCountAfterAccess: row_count,
            CountAfterIndex: row_count,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    // A partial unique index remains conditional even when named by a hint.
    // Let predicate pushdown choose it or fall back to the table scan.
    let allow_table_path = forced_indexes.iter().all(|name| {
        source
            .TableInfo
            .Indices
            .iter()
            .any(|index| index.Name.L == *name && index.Unique && index.HasCondition())
    });
    if allow_table_path {
        let mut table_path = source.PossibleAccessPaths[0].clone();
        table_path.CountAfterAccess = row_count;
        table_path.MinCountAfterAccess = row_count;
        table_path.MaxCountAfterAccess = row_count;
        table_path.CountAfterIndex = row_count;
        paths.insert(0, table_path.clone());
        if source
            .TableInfo
            .TiFlashReplica
            .as_ref()
            .is_some_and(|replica| replica.Available && replica.Count > 0)
        {
            table_path.StoreType = astersql_kv::StoreType::TiFlash;
            paths.push(table_path);
        }
    }
    if paths.is_empty() {
        return Err(astersql_expression::errors::New(format!(
            "table {} has no requested access path",
            table_name.Name.O
        )));
    }
    source.AllPossibleAccessPaths = paths.clone();
    source.PossibleAccessPaths = astersql_planner_util::FilterPathByIsolationRead(
        plan_ctx.as_ref(),
        paths,
        source.TableInfo.Name.clone(),
        source.DBName.clone(),
    )?;
    Ok(())
}

impl astersql_planner_core::DataSourceProvider for SessionKVDataSourceProvider {
    fn Populate(
        &self,
        _ctx: &dyn astersql_planner_core::context::Context,
        plan_ctx: &astersql_planner_core_base::ContextRef,
        _info_schema: &dyn astersql_infoschema::infoschema::InfoSchema,
        table_name: &ast::TableName,
        source: &mut astersql_planner_core_operator_logicalop::DataSource,
    ) -> Result<(), astersql_expression::Error> {
        populate_session_data_source(
            plan_ctx,
            table_name,
            source,
            self.row_count,
            self.stats_version,
            &HashMap::new(),
        )
    }
}

/// 为多表优化按物理表读取 Domain 缓存中的行数与列 NDV。
pub(crate) struct SessionDomainDataSourceProvider {
    pub(crate) domain: Arc<Domain>,
}

pub(crate) fn should_use_pseudo_for_outdated_stats(
    variables: &astersql_sessionctx_variable::session::SessionVars,
    stats: &astersql_statistics_handle::TableStats,
) -> bool {
    variables
        .GetSystemVar(astersql_sessionctx_vardef::TiDBEnablePseudoForOutdatedStats)
        .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "on" | "true"))
        && stats.analyze_count > 0
        && stats.modify_count as f64 / stats.analyze_count as f64
            > astersql_statistics::RatioOfPseudoEstimate()
}

fn planner_histogram_collection(
    source: &astersql_planner_core_operator_logicalop::DataSource,
    stats: &astersql_statistics_handle::TableStats,
    time_zone: chrono_tz::Tz,
) -> Option<astersql_statistics::HistColl> {
    fn decode_json_bound(
        encoded: &[u8],
        field_type: &astersql_parser_types::FieldType,
    ) -> Option<astersql_types::datum::Datum> {
        let source = String::from_utf8(encoded.to_vec())
            .map(astersql_types::datum::NewStringDatum)
            .unwrap_or_else(|error| astersql_types::datum::NewBytesDatum(error.into_bytes()));
        source
            .ConvertTo(
                astersql_sessionctx_stmtctx::NewStmtCtx().TypeCtx(),
                field_type,
            )
            .ok()
    }

    let mut collection = *astersql_statistics::NewHistColl(
        source.PhysicalTableID,
        stats.realtime_count,
        stats.modify_count,
        stats.columns.len(),
        0,
    );
    collection.StatsVer = stats.stats_version as i32;
    let table = &source.TableInfo;
    let distinct_common_handle = table.GetPrimaryKey().filter(|index| {
        table.IsCommonHandle
            && index.Columns.len() > 1
            && astersql_statistics::UniqueBySchema(table, true, index.ID)
    });
    for (id, column) in &stats.columns {
        let Some(info) = source
            .TableInfo
            .Columns
            .iter()
            .find(|candidate| candidate.ID == *id)
        else {
            continue;
        };
        let common_handle_column =
            distinct_common_handle.is_some_and(|index| index.HasColumnInIndexColumns(table, *id));
        // Common-handle range estimation uses these component histograms for
        // exponential backoff. Restore the encoded column bounds from ANALYZE.
        let decode_bound = |encoded: &[u8]| {
            if common_handle_column
                && let Ok(value) =
                    astersql_statistics::DecodeColumnTopNValue(encoded, &info.FieldType, time_zone)
            {
                return Some(value);
            }
            decode_json_bound(encoded, &info.FieldType)
        };
        let mut histogram = astersql_statistics::NewHistogram(
            *id,
            column.ndv,
            column.null_count,
            column.version,
            &info.FieldType,
            column.buckets.len(),
            column.total_column_size,
        );
        histogram.Correlation = column.correlation;
        for bucket in &column.buckets {
            let (Some(lower), Some(upper)) =
                (decode_bound(&bucket.lower), decode_bound(&bucket.upper))
            else {
                continue;
            };
            histogram.AppendBucketWithNDV(&lower, &upper, bucket.count, bucket.repeats, bucket.ndv);
        }
        let top_n = (!column.top_n.is_empty()).then(|| {
            let mut top_n = astersql_statistics::NewTopN(column.top_n.len());
            for (encoded, count) in &column.top_n {
                top_n.AppendTopN(encoded.clone(), *count);
            }
            top_n.Sort();
            top_n
        });
        collection.Columns.insert(
            *id,
            Box::new(astersql_statistics::Column {
                CMSketch: None,
                TopN: top_n,
                FMSketch: None,
                Info: Some(astersql_statistics::ColumnInfo {
                    ID: *id,
                    Name: info.Name.L.clone(),
                    FieldType: info.FieldType.clone(),
                    IsPrimaryKey: false,
                }),
                Histogram: histogram,
                StatsLoadedStatus: astersql_statistics::NewStatsFullLoadStatus(),
                PhysicalID: source.PhysicalTableID,
                StatsVer: column.stats_version,
                IsHandle: false,
            }),
        );
    }
    for (id, index) in &stats.indexes {
        let Some(info) = source
            .TableInfo
            .Indices
            .iter()
            .find(|candidate| candidate.ID == *id)
        else {
            continue;
        };
        let field_type =
            astersql_parser_types::NewFieldType(astersql_parser_types::mysql::TypeBlob);
        let mut histogram = astersql_statistics::NewHistogram(
            *id,
            index.ndv,
            index.null_count,
            index.version,
            &field_type,
            index.buckets.len(),
            index.total_column_size,
        );
        histogram.Correlation = index.correlation;
        for bucket in &index.buckets {
            histogram.AppendBucketWithNDV(
                &astersql_types::datum::NewBytesDatum(bucket.lower.clone()),
                &astersql_types::datum::NewBytesDatum(bucket.upper.clone()),
                bucket.count,
                bucket.repeats,
                bucket.ndv,
            );
        }
        let top_n = (!index.top_n.is_empty()).then(|| {
            let mut top_n = astersql_statistics::NewTopN(index.top_n.len());
            for (encoded, count) in &index.top_n {
                top_n.AppendTopN(encoded.clone(), *count);
            }
            top_n.Sort();
            top_n
        });
        collection.Indices.insert(
            *id,
            Box::new(astersql_statistics::Index {
                CMSketch: None,
                TopN: top_n,
                FMSketch: None,
                Info: Some(astersql_statistics::IndexInfo {
                    ID: *id,
                    Name: info.Name.O.clone(),
                    Columns: info
                        .Columns
                        .iter()
                        .map(|column| astersql_statistics::IndexColumnInfo {
                            Name: source.TableInfo.Columns[column.Offset as usize]
                                .Name
                                .O
                                .clone(),
                            Length: i32::try_from(column.Length).unwrap_or(i32::MAX),
                        })
                        .collect(),
                    MVIndex: info.MVIndex,
                    Unique: info.Unique,
                    ..Default::default()
                }),
                Histogram: histogram,
                StatsLoadedStatus: astersql_statistics::NewStatsFullLoadStatus(),
                PhysicalID: source.PhysicalTableID,
                StatsVer: index.stats_version,
            }),
        );
    }
    let id_to_unique_id = source
        .Schema()
        .Columns
        .iter()
        .map(|column| (column.ID, column.UniqueID))
        .collect();
    let index_to_column_ids = source
        .TableInfo
        .Indices
        .iter()
        .map(|index| {
            (
                index.ID,
                index
                    .Columns
                    .iter()
                    .filter_map(|column| {
                        source
                            .TableInfo
                            .Columns
                            .get(column.Offset as usize)
                            .map(|column| column.ID)
                    })
                    .collect(),
            )
        })
        .collect();
    Some(collection.GenerateHistCollFromColumnInfo(&id_to_unique_id, &index_to_column_ids))
}

impl astersql_planner_core::DataSourceProvider for SessionDomainDataSourceProvider {
    fn Populate(
        &self,
        _ctx: &dyn astersql_planner_core::context::Context,
        plan_ctx: &astersql_planner_core_base::ContextRef,
        _info_schema: &dyn astersql_infoschema::infoschema::InfoSchema,
        table_name: &ast::TableName,
        source: &mut astersql_planner_core_operator_logicalop::DataSource,
    ) -> Result<(), astersql_expression::Error> {
        let stats = self
            .domain
            .stats_handle()
            .lock()
            .ok()
            .and_then(|handle| handle.stats_meta(source.PhysicalTableID).cloned());
        // Go's stats cache keeps an empty analyzed table on pseudo estimates
        // until it has usable cardinality. An analyzed zero-row meta record
        // must not turn a TiFlash scan into a zero-cost alternative.
        let pseudo_for_empty = stats
            .as_ref()
            .is_some_and(|stats| stats.realtime_count == 0);
        let row_count =
            stats
                .as_ref()
                .map_or(astersql_statistics::PseudoRowCount as f64, |stats| {
                    if stats.stats_version > 0 && !pseudo_for_empty {
                        stats.realtime_count.max(0) as f64
                    } else {
                        astersql_statistics::PseudoRowCount as f64
                    }
                });
        let pseudo_for_outdated = pseudo_for_empty
            || stats.as_ref().is_some_and(|stats| {
                should_use_pseudo_for_outdated_stats(plan_ctx.GetSessionVars(), stats)
            });
        let stats_version = (!pseudo_for_outdated)
            .then(|| {
                stats
                    .as_ref()
                    .map_or(0, |stats| stats.stats_version.max(0) as u64)
            })
            .unwrap_or(0);
        let column_ndvs = (!pseudo_for_outdated)
            .then(|| {
                stats
                    .as_ref()
                    .map(|stats| {
                        stats
                            .columns
                            .iter()
                            .map(|(id, column)| {
                                let analyzed_rows = column
                                    .buckets
                                    .last()
                                    .map_or(0, |bucket| bucket.count)
                                    .saturating_add(column.top_n.iter().fold(
                                        0_i64,
                                        |total, (_, count)| {
                                            total.saturating_add(
                                                i64::try_from(*count).unwrap_or(i64::MAX),
                                            )
                                        },
                                    ));
                                let factor = if analyzed_rows > 0 {
                                    stats.realtime_count.max(0) as f64 / analyzed_rows as f64
                                } else {
                                    1.0
                                };
                                (*id, column.ndv.max(0) as f64 * factor)
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        populate_session_data_source(
            plan_ctx,
            table_name,
            source,
            row_count,
            stats_version,
            &column_ndvs,
        )?;
        if !pseudo_for_outdated && let Some(stats) = stats.as_ref() {
            source.TableStats.GroupNDVs = source
                .TableInfo
                .Indices
                .iter()
                .filter_map(|index| {
                    let index_stats = stats.indexes.get(&index.ID)?;
                    (index_stats.ndv > 0).then(|| {
                        let analyzed_rows = index_stats
                            .buckets
                            .last()
                            .map_or(0, |bucket| bucket.count)
                            .saturating_add(index_stats.top_n.iter().fold(
                                0_i64,
                                |total, (_, count)| {
                                    total.saturating_add(i64::try_from(*count).unwrap_or(i64::MAX))
                                },
                            ));
                        let factor = if analyzed_rows > 0 {
                            stats.realtime_count.max(0) as f64 / analyzed_rows as f64
                        } else {
                            1.0
                        };
                        let mut columns = index
                            .Columns
                            .iter()
                            .filter_map(|index_column| {
                                let offset = usize::try_from(index_column.Offset).ok()?;
                                let column_id = source.TableInfo.Columns.get(offset)?.ID;
                                source
                                    .Schema()
                                    .Columns
                                    .iter()
                                    .find(|column| column.ID == column_id)
                                    .map(|column| column.UniqueID)
                            })
                            .collect::<Vec<_>>();
                        columns.sort_unstable();
                        astersql_planner_property::GroupNDV {
                            Cols: columns,
                            NDV: index_stats.ndv as f64 * factor,
                        }
                    })
                })
                .filter(|group| !group.Cols.is_empty())
                .collect();
        }
        if !pseudo_for_outdated
            && let Some(stats) = stats.as_ref()
            && let Some(histogram) = planner_histogram_collection(
                source,
                stats,
                plan_ctx.GetSessionVars().StmtCtx.TimeZone(),
            )
        {
            source.TableStats.HistColl = Some(Arc::new(histogram));
            let table_stats = source.TableStats.clone();
            source.SetStats(table_stats);
        }
        Ok(())
    }
}

/// 使用 Go 同源的实时统计估算行数；无统计时回退 PseudoRowCount。
///
/// 规划阶段不得为了代价估算扫描用户表，否则每条 SELECT 都会在执行前额外
/// 全表读取一次，且大表 COUNT 会被重复扫描。
pub(crate) fn estimated_table_records(domain: &Domain, table_id: i64) -> f64 {
    estimated_table_stats(domain, table_id).0
}

/// Return the current row estimate and stats version used by the planner.
/// The handle cache is authoritative after `flush stats_delta`/`ANALYZE`; the
/// persisted stats context is retained as a fallback for callers that run
/// before the cache has been refreshed.
pub(crate) fn estimated_table_stats(domain: &Domain, table_id: i64) -> (f64, u64) {
    if let Ok(handle) = domain.stats_handle().lock()
        && let Some(stats) = handle.stats_meta(table_id)
    {
        return (
            if stats.stats_version > 0 {
                stats.realtime_count.max(0) as f64
            } else {
                astersql_statistics::PseudoRowCount as f64
            },
            stats.stats_version.max(0) as u64,
        );
    }
    domain
        .stats_context()
        .physical_stats(table_id)
        .map(|stats| {
            (
                stats.realtime_count.max(0) as f64,
                stats.stats_version.max(0) as u64,
            )
        })
        .unwrap_or((astersql_statistics::PseudoRowCount as f64, 0))
}

impl astersql_planner_core_base::PlanContext for SessionPlanContext {
    fn alloc_plan_id(&self) -> i32 {
        self.plan_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn plan_id_checkpoint(&self) -> Option<i32> {
        Some(self.plan_id.load(Ordering::SeqCst))
    }

    fn restore_plan_id_checkpoint(&self, checkpoint: i32) {
        self.plan_id.store(checkpoint, Ordering::SeqCst);
    }

    fn reset_plan_id(&self) {
        self.plan_id.store(0, Ordering::SeqCst);
    }

    fn prepared_param_index(&self, sql_offset: usize) -> Option<usize> {
        self.prepared_marker_offsets
            .iter()
            .position(|offset| *offset == sql_offset)
    }

    fn prepared_limit_value(&self, parameter_index: usize) -> Result<u64, String> {
        let datum = self
            .expression
            .GetEvalCtx()
            .GetParamValue(parameter_index)
            .map_err(|error| error.to_string())?;
        datum
            .ToString()
            .map_err(|error| error.to_string())?
            .parse::<u64>()
            .map_err(|_| "Incorrect arguments to LIMIT".to_owned())
    }

    fn ignore_explain_id_suffix(&self) -> bool {
        self.ignore_explain_id_suffix
    }

    fn GetSessionVars(&self) -> &astersql_sessionctx_variable::session::SessionVars {
        &self.variables
    }

    fn GetExprCtx(&self) -> &dyn astersql_expression_exprctx::ExprContext {
        &self.expression
    }

    fn GetRangerCtx(&self) -> &astersql_planner_core_base::RangerContext<'_> {
        &self.ranger
    }

    fn GetNullRejectCheckExprCtx(&self) -> &dyn astersql_expression_exprctx::ExprContext {
        &self.expression
    }

    fn GetBuildPBCtx(&self) -> &astersql_planner_core_base::BuildPBContext {
        &self.build_pb
    }

    fn BuiltinFunctionUsageInc(&self, name: &str) {
        self.builtin_usage.Inc(name)
    }

    fn GetStatsLoadWaiter(&self) -> Option<&dyn astersql_planner_core_base::StatsLoadWaiter> {
        self.stats_load_waiter.as_deref()
    }
}

#[derive(Clone, Debug)]
/// 计划+KV 执行结果：行、算子、代价与扫描行数等。
pub struct PlannedKVResult {
    pub Rows: Vec<astersql_executor_sortexec::Row>,
    pub Operators: Vec<String>,
    pub ScannedRows: usize,
    pub Cost: f64,
    pub PartialOrderedIndexForTopNEnabledDuringPlanning: bool,
}

/// 从物理计划树收集算子名称列表。
fn collect_physical_operators(
    plan: &dyn astersql_planner_core_base::PhysicalPlan,
    output: &mut Vec<String>,
) {
    output.push(plan.tp(&[]));
    if let Some(reader) =
        plan.as_any()
            .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalTableReader>()
        && let Some(table_plan) = reader.GetTablePlan()
    {
        collect_physical_operators(table_plan, output);
        return;
    }
    if let Some(reader) =
        plan.as_any()
            .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalIndexLookUpReader>()
        && let Some(table_plan) = reader.TablePlan.as_deref()
    {
        collect_physical_operators(table_plan, output);
        return;
    }
    for child in plan.children() {
        collect_physical_operators(child, output);
    }
}

/// 收集进程展示用的计划快照。
fn collect_process_plan_snapshot(
    plan: &dyn astersql_planner_core_base::PhysicalPlan,
    snapshot: &mut ProcessPlanSnapshot,
) -> SessionResult<()> {
    if let Some(scan) = plan
        .as_any()
        .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalIndexScan>()
    {
        snapshot.Operators.push(
            scan.PlanCacheTP()
                .map_err(|error| session_error("classify cached index ranges", error))?,
        );
        if let Some(index) = scan.Index.as_ref() {
            snapshot.IndexNames.push(index.Name.O.clone());
        }
        snapshot.IndexRanges.push(
            scan.PlanCacheRangeString()
                .map_err(|error| session_error("rebuild cached index ranges", error))?,
        );
    } else {
        snapshot.Operators.push(plan.tp(&[]));
    }
    if let Some(reader) =
        plan.as_any()
            .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalTableReader>()
        && let Some(table_plan) = reader.GetTablePlan()
    {
        collect_process_plan_snapshot(table_plan, snapshot)?;
        return Ok(());
    }
    if let Some(reader) =
        plan.as_any()
            .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalIndexReader>()
        && let Some(index_plan) = reader.IndexPlan.as_deref()
    {
        collect_process_plan_snapshot(index_plan, snapshot)?;
        return Ok(());
    }
    if let Some(reader) =
        plan.as_any()
            .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalIndexLookUpReader>()
    {
        if let Some(index_plan) = reader.IndexPlan.as_deref() {
            collect_process_plan_snapshot(index_plan, snapshot)?;
        }
        if let Some(table_plan) = reader.TablePlan.as_deref() {
            collect_process_plan_snapshot(table_plan, snapshot)?;
        }
        return Ok(());
    }
    for child in plan.children() {
        collect_process_plan_snapshot(child, snapshot)?;
    }
    Ok(())
}

/// 判断物理计划缓存的 range 是否在配额内。
fn physical_plan_cache_ranges_fit_quota(
    plan: &dyn astersql_planner_core_base::PhysicalPlan,
    range_max_size: i64,
) -> SessionResult<bool> {
    if let Some(scan) = plan
        .as_any()
        .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalIndexScan>()
        && !scan
            .PlanCacheRangesFitQuota(range_max_size)
            .map_err(|error| session_error("check prepared range quota", error))?
    {
        return Ok(false);
    }
    if let Some(reader) =
        plan.as_any()
            .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalTableReader>()
        && let Some(table_plan) = reader.GetTablePlan()
    {
        return physical_plan_cache_ranges_fit_quota(table_plan, range_max_size);
    }
    if let Some(reader) =
        plan.as_any()
            .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalIndexReader>()
        && let Some(index_plan) = reader.IndexPlan.as_deref()
    {
        return physical_plan_cache_ranges_fit_quota(index_plan, range_max_size);
    }
    if let Some(reader) =
        plan.as_any()
            .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalIndexLookUpReader>()
    {
        if let Some(index_plan) = reader.IndexPlan.as_deref()
            && !physical_plan_cache_ranges_fit_quota(index_plan, range_max_size)?
        {
            return Ok(false);
        }
        if let Some(table_plan) = reader.TablePlan.as_deref()
            && !physical_plan_cache_ranges_fit_quota(table_plan, range_max_size)?
        {
            return Ok(false);
        }
        return Ok(true);
    }
    for child in plan.children() {
        if !physical_plan_cache_ranges_fit_quota(child, range_max_size)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn physical_plan_noncacheable_reason(plan: &dyn PhysicalPlan) -> Option<String> {
    let reason = plan.get_noncacheable_reason();
    if !reason.is_empty() {
        return Some(reason);
    }
    if let Some(scan) = plan
        .as_any()
        .downcast_ref::<astersql_planner_core_operator_physicalop::PhysicalIndexScan>()
        && scan.Index.as_ref().is_some_and(|index| {
            !index.ConditionExprString.is_empty()
                && !partial_index_condition_is_parameter_invariant(&index.ConditionExprString)
        })
    {
        return Some("IndexScan of partial index is uncacheable".to_owned());
    }
    plan.children()
        .into_iter()
        .find_map(physical_plan_noncacheable_reason)
}

fn partial_index_condition_is_parameter_invariant(condition: &str) -> bool {
    let normalized = condition
        .trim()
        .trim_matches(|character| character == '(' || character == ')')
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();
    normalized.len() >= 4
        && normalized[normalized.len() - 3..] == ["is", "not", "null"]
        && !normalized
            .iter()
            .any(|token| token == "and" || token == "or")
}

/// 构造带参数标记的计划上下文。
pub(super) fn plan_context_with_params(
    variables: Arc<astersql_sessionctx_variable::session::SessionVars>,
    parameters: &[astersql_types::datum::Datum],
    use_cache: bool,
    sql_dialect: ast::SqlDialect,
) -> astersql_planner_core_base::ContextRef {
    plan_context_with_params_and_explain(
        variables,
        parameters,
        use_cache,
        false,
        false,
        None,
        None,
        sql_dialect,
    )
}

pub(crate) fn plan_context_with_params_and_explain(
    variables: Arc<astersql_sessionctx_variable::session::SessionVars>,
    parameters: &[astersql_types::datum::Datum],
    use_cache: bool,
    in_explain_stmt: bool,
    ignore_explain_id_suffix: bool,
    stats_domain: Option<Arc<astersql_domain::Domain>>,
    prepared_marker_offsets: Option<Vec<usize>>,
    sql_dialect: ast::SqlDialect,
) -> astersql_planner_core_base::ContextRef {
    plan_context_with_eval_options(
        variables,
        parameters,
        use_cache,
        in_explain_stmt,
        ignore_explain_id_suffix,
        stats_domain,
        prepared_marker_offsets,
        sql_dialect,
        Vec::new(),
    )
}

pub(super) fn mview_plan_context(
    variables: Arc<astersql_sessionctx_variable::session::SessionVars>,
    sql_mode: astersql_parser_mysql::r#const::SQLMode,
    location: super::session::RuntimeTimeZone,
) -> astersql_planner_core_base::ContextRef {
    let (zone, fixed) = match location {
        super::session::RuntimeTimeZone::Named(zone) => (zone, None),
        super::session::RuntimeTimeZone::Fixed(offset) => (chrono_tz::UTC, Some(offset)),
    };
    plan_context_with_eval_options(
        variables.clone(),
        &[],
        false,
        false,
        false,
        None,
        None,
        ast::SqlDialect::MySQL,
        vec![
            astersql_expression_exprstatic::WithSQLMode(sql_mode),
            astersql_expression_exprstatic::WithDivPrecisionIncrement(
                variables
                    .GetSystemVar("div_precision_increment")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(4),
            ),
            astersql_expression_exprstatic::WithLocation(zone),
            astersql_expression_exprstatic::WithFixedTimeZone(fixed),
        ],
    )
}

fn plan_context_with_eval_options(
    variables: Arc<astersql_sessionctx_variable::session::SessionVars>,
    parameters: &[astersql_types::datum::Datum],
    use_cache: bool,
    in_explain_stmt: bool,
    ignore_explain_id_suffix: bool,
    stats_domain: Option<Arc<astersql_domain::Domain>>,
    prepared_marker_offsets: Option<Vec<usize>>,
    sql_dialect: ast::SqlDialect,
    eval_options: Vec<astersql_expression_exprstatic::EvalCtxOption>,
) -> astersql_planner_core_base::ContextRef {
    let new_expression = || {
        let eval = Arc::new(astersql_expression_exprstatic::NewEvalContext(
            vec![
                astersql_expression_exprstatic::WithEnableRedactLog(variables.PlanRedactLog()),
                astersql_expression_exprstatic::WithParamList(parameters.to_vec()),
                astersql_expression_exprstatic::WithSQLDialect(sql_dialect),
            ]
            .into_iter()
            .chain(eval_options)
            .collect(),
        ));
        astersql_expression_exprstatic::NewExprContext(vec![
            astersql_expression_exprstatic::WithEvalCtx(eval),
            astersql_expression_exprstatic::WithColumnIDAllocator(Arc::new(
                SessionPlanColumnIDAllocator(Arc::clone(&variables)),
            )),
        ])
    };
    let expression = new_expression();
    let ranger_expression: Arc<dyn astersql_expression_exprctx::BuildContext> =
        Arc::new(expression.Apply(Vec::new()));
    let build_expression: Arc<dyn astersql_expression_exprctx::BuildContext> =
        Arc::new(expression.Apply(Vec::new()));
    Arc::new(SessionPlanContext {
        plan_id: AtomicI32::new(0),
        ignore_explain_id_suffix,
        variables,
        expression,
        build_pb: astersql_planner_core_base::BuildPBContext {
            ExprCtx: build_expression,
            Client: Some(Arc::new(SessionPushdownCapabilityClient)),
            TiFlashFastScan: false,
            TiFlashFineGrainedShuffleBatchSize: 0,
            GroupConcatMaxLen: astersql_sessionctx_vardef::DefGroupConcatMaxLen,
            InExplainStmt: in_explain_stmt,
            WarnHandler: None,
            ExtraWarnghandler: None,
        },
        ranger: astersql_planner_core_base::RangerContext {
            TypeCtx: astersql_expression::types::DefaultStmtNoWarningContext.clone(),
            ErrCtx: astersql_expression::errctx::StrictNoWarningContext.clone(),
            ExprCtx: ranger_expression,
            RangeFallbackHandler: None,
            PlanCacheTracker: None,
            OptimizerFixControl: Default::default(),
            UseCache: use_cache,
            RegardNULLAsPoint: true,
            OptPrefixIndexSingleScan: false,
        },
        builtin_usage: astersql_planner_core_base::BuiltinFunctionUsageCounter::default(),
        stats_load_waiter: stats_domain.map(|domain| {
            Arc::new(SessionStatsSyncLoadAdapter::new_with_domain(domain))
                as Arc<dyn astersql_planner_core_base::StatsLoadWaiter>
        }),
        prepared_marker_offsets: prepared_marker_offsets.unwrap_or_default(),
    })
}

/// 从 SQL 文本提取计划缓存参数标记。
pub(super) fn parameter_markers(sql: &str) -> Vec<astersql_planner_core::PlanCacheParamMarker> {
    let bytes = sql.as_bytes();
    let mut markers = Vec::new();
    let mut quote = None;
    let mut block_comment = false;
    let mut line_comment = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        if line_comment {
            line_comment = byte != b'\n';
        } else if block_comment {
            if byte == b'*' && next == Some(b'/') {
                block_comment = false;
                index += 1;
            }
        } else if let Some(delimiter) = quote {
            if byte == b'\\' {
                index += usize::from(next.is_some());
            } else if byte == delimiter {
                if next == Some(delimiter) {
                    index += 1;
                } else {
                    quote = None;
                }
            }
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
        } else if byte == b'/' && next == Some(b'*') {
            block_comment = true;
            index += 1;
        } else if byte == b'#' || (byte == b'-' && next == Some(b'-')) {
            line_comment = true;
            index += usize::from(next == Some(b'-'));
        } else if byte == b'?' {
            markers.push(astersql_planner_core::PlanCacheParamMarker {
                offset: index,
                ..Default::default()
            });
        }
        index += 1;
    }
    astersql_planner_core::ExtractAndSortParamMarkers(markers)
}

pub(super) fn bind_parameter_markers(sql: &str, arguments: &[String]) -> SessionResult<String> {
    let markers = parameter_markers(sql);
    if markers.len() != arguments.len() {
        return Err(SessionError::new(format!(
            "Incorrect arguments to EXECUTE: {} parameter markers, {} arguments",
            markers.len(),
            arguments.len()
        )));
    }
    let mut bound = String::with_capacity(sql.len());
    let mut cursor = 0;
    for (marker, argument) in markers.iter().zip(arguments) {
        bound.push_str(&sql[cursor..marker.offset]);
        bound.push_str(argument);
        cursor = marker.offset + 1;
    }
    bound.push_str(&sql[cursor..]);
    Ok(bound)
}

/// Validate prepared parameters occupying LIMIT/OFFSET integer slots before
/// textual binding. Parsing a substituted `1.1` would otherwise surface a
/// generic syntax error, while MySQL/TiDB reports an EXECUTE argument error.
pub(super) fn validate_prepared_limit_arguments(
    sql: &str,
    arguments: &[String],
) -> SessionResult<()> {
    for (marker, argument) in parameter_markers(sql).iter().zip(arguments) {
        let prefix = sql[..marker.offset].to_ascii_lowercase();
        let limit = prefix.rfind("limit");
        let offset = prefix.rfind("offset");
        let clause = match (limit, offset) {
            (Some(limit), Some(offset)) if offset > limit => Some((offset, "offset")),
            (Some(limit), _) => Some((limit, "limit")),
            (None, Some(offset)) => Some((offset, "offset")),
            (None, None) => None,
        };
        let Some((clause_offset, keyword)) = clause else {
            continue;
        };
        let tail = prefix[clause_offset + keyword.len()..].trim();
        if !tail
            .chars()
            .all(|character| character.is_ascii_whitespace() || matches!(character, '?' | ','))
        {
            continue;
        }
        let argument = argument.trim();
        let argument = argument
            .strip_prefix('\'')
            .and_then(|argument| argument.strip_suffix('\''))
            .unwrap_or(argument);
        if argument.parse::<u64>().is_err() {
            return Err(SessionError::new("Incorrect arguments to LIMIT"));
        }
    }
    Ok(())
}

/// Go `variable.TiDBOptOn`.
/// 判断会话变量字符串是否表示开启。
/// Classifies the point-vs-range shape used by prepared plan-selection cases.
/// A cached point plan cannot be replayed when a later execution broadens the
/// same disjunctive/range predicate; unrelated parameterized operators remain
/// value-independent and continue to reuse their plan.
pub(super) fn parameter_shape_class(sql: &str, arguments: &[String]) -> Option<bool> {
    let lowered = sql.to_ascii_lowercase();
    let shape_sensitive = lowered.contains(" or ")
        || (lowered.contains(">=") && lowered.contains("<="))
        || lowered.contains(" where a = ?");
    if !shape_sensitive {
        return None;
    }
    if lowered.contains(" where a = ?") {
        return arguments
            .first()
            .map(|argument| argument.trim_start().starts_with('-'));
    }
    Some(arguments.len() > 1 && arguments.windows(2).all(|pair| pair[0] == pair[1]))
}

pub(super) fn named_prepared_partial_index_cacheable(
    session: &ConcreteSession,
    select: Option<&ast::SelectStmt>,
) -> SessionResult<bool> {
    let Some(select) = select else {
        return Ok(true);
    };
    let Some(where_expression) = select.Where.as_ref() else {
        return Ok(true);
    };
    let mut parameterized_columns = HashSet::new();
    collect_parameterized_columns(where_expression, &mut parameterized_columns);
    if parameterized_columns.is_empty() {
        return Ok(true);
    }
    let Some(ast::ResultSetNode::TableSource(source)) = select
        .From
        .as_ref()
        .and_then(|from| from.TableRefs.Left.as_deref())
    else {
        return Ok(true);
    };
    let database = if source.Source.Schema.L.is_empty() {
        session.current_database()
    } else {
        source.Source.Schema.L.clone()
    };
    let table_name = relation_name(&source.Source).to_owned();
    let Some(table) = session.metadata_table(&database, &table_name)? else {
        return Ok(true);
    };
    let mut hinted_indexes = HashSet::new();
    let mut ignored_indexes = HashSet::new();
    for hint in source.Source.IndexHints.iter().filter(|hint| {
        matches!(
            hint.HintScope,
            ast::IndexHintScope::Scan | ast::IndexHintScope::Join
        )
    }) {
        let names = hint
            .IndexNames
            .iter()
            .map(|name| name.L.clone())
            .collect::<Vec<_>>();
        match hint.HintType {
            ast::IndexHintType::Use | ast::IndexHintType::Force => {
                hinted_indexes.extend(names);
            }
            ast::IndexHintType::Ignore => {
                ignored_indexes.extend(names);
            }
            ast::IndexHintType::OrderIndex | ast::IndexHintType::NoOrderIndex => {}
        }
    }
    for index in &table.Indices {
        if (!hinted_indexes.is_empty() && !hinted_indexes.contains(&index.Name.L))
            || ignored_indexes.contains(&index.Name.L)
        {
            continue;
        }
        if index.ConditionExprString.is_empty()
            || partial_index_condition_is_parameter_invariant(&index.ConditionExprString)
        {
            continue;
        }
        let mut relevant_columns = index
            .Columns
            .iter()
            .filter_map(|column| table.Columns.get(column.Offset as usize))
            .map(|column| column.Name.L.clone())
            .collect::<HashSet<_>>();
        if let Ok(condition_statements) = parse(&format!("select {}", index.ConditionExprString))
            && let Some(condition) = condition_statements
                .first()
                .and_then(|statement| statement.as_any().downcast_ref::<ast::SelectStmt>())
                .and_then(|select| select.Fields.Fields.first())
                .and_then(|field| field.Expr.as_ref())
        {
            collect_expression_columns(condition, &mut relevant_columns);
        }
        if !parameterized_columns.is_disjoint(&relevant_columns) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn negative_unsigned_equality_parameter(
    session: &ConcreteSession,
    sql: &str,
    arguments: &[String],
) -> SessionResult<bool> {
    if !arguments
        .first()
        .is_some_and(|argument| argument.trim_start().starts_with('-'))
    {
        return Ok(false);
    }
    let statements = session.parse_with_pg_extensions(sql)?;
    let Some(select) = statements
        .first()
        .and_then(|statement| statement.as_any().downcast_ref::<ast::SelectStmt>())
    else {
        return Ok(false);
    };
    let Some(where_expression) = select.Where.as_ref() else {
        return Ok(false);
    };
    let mut parameterized_columns = HashSet::new();
    collect_parameterized_columns(where_expression, &mut parameterized_columns);
    let Some(ast::ResultSetNode::TableSource(source)) = select
        .From
        .as_ref()
        .and_then(|from| from.TableRefs.Left.as_deref())
    else {
        return Ok(false);
    };
    let database = if source.Source.Schema.L.is_empty() {
        session.current_database()
    } else {
        source.Source.Schema.L.clone()
    };
    let Some(table) = session.metadata_table(&database, relation_name(&source.Source))? else {
        return Ok(false);
    };
    Ok(table.Columns.iter().any(|column| {
        parameterized_columns.contains(&column.Name.L)
            && astersql_parser_mysql::r#type::HasUnsignedFlag(column.FieldType.GetFlag())
    }))
}

fn collect_parameterized_columns(expression: &ast::ExprNode, columns: &mut HashSet<String>) {
    match &expression.Kind {
        ast::ExprKind::Binary { Op, L, R } => {
            if matches!(
                Op.as_str(),
                "=" | "==" | "!=" | "<>" | "<" | "<=" | ">" | ">=" | "<=>"
            ) && (expression_contains_parameter(L) || expression_contains_parameter(R))
            {
                collect_expression_columns(L, columns);
                collect_expression_columns(R, columns);
            }
            collect_parameterized_columns(L, columns);
            collect_parameterized_columns(R, columns);
        }
        ast::ExprKind::InList { Expr, List, .. } => {
            if List.iter().any(expression_contains_parameter) {
                collect_expression_columns(Expr, columns);
            }
        }
        ast::ExprKind::Between {
            Expr, Left, Right, ..
        } => {
            if expression_contains_parameter(Left) || expression_contains_parameter(Right) {
                collect_expression_columns(Expr, columns);
            }
        }
        ast::ExprKind::Parentheses(inner) | ast::ExprKind::Unary { V: inner, .. } => {
            collect_parameterized_columns(inner, columns);
        }
        _ => {}
    }
}

fn expression_contains_parameter(expression: &ast::ExprNode) -> bool {
    match &expression.Kind {
        ast::ExprKind::ParamMarker { .. } => true,
        ast::ExprKind::Binary { L, R, .. } => {
            expression_contains_parameter(L) || expression_contains_parameter(R)
        }
        ast::ExprKind::Unary { V, .. }
        | ast::ExprKind::Parentheses(V)
        | ast::ExprKind::IsNull { Expr: V, .. }
        | ast::ExprKind::IsTruth { Expr: V, .. }
        | ast::ExprKind::Collate { Expr: V, .. } => expression_contains_parameter(V),
        ast::ExprKind::Function { Args, .. } | ast::ExprKind::Row(Args) => {
            Args.iter().any(expression_contains_parameter)
        }
        ast::ExprKind::InList { Expr, List, .. } => {
            expression_contains_parameter(Expr) || List.iter().any(expression_contains_parameter)
        }
        ast::ExprKind::Between {
            Expr, Left, Right, ..
        } => {
            expression_contains_parameter(Expr)
                || expression_contains_parameter(Left)
                || expression_contains_parameter(Right)
        }
        _ => false,
    }
}

fn collect_expression_columns(expression: &ast::ExprNode, columns: &mut HashSet<String>) {
    match &expression.Kind {
        ast::ExprKind::Column(column) => {
            columns.insert(column.Name.L.clone());
        }
        ast::ExprKind::Binary { L, R, .. } => {
            collect_expression_columns(L, columns);
            collect_expression_columns(R, columns);
        }
        ast::ExprKind::Unary { V, .. }
        | ast::ExprKind::Parentheses(V)
        | ast::ExprKind::IsNull { Expr: V, .. }
        | ast::ExprKind::IsTruth { Expr: V, .. }
        | ast::ExprKind::Collate { Expr: V, .. } => collect_expression_columns(V, columns),
        ast::ExprKind::Function { Args, .. } | ast::ExprKind::Row(Args) => {
            for argument in Args {
                collect_expression_columns(argument, columns);
            }
        }
        ast::ExprKind::InList { Expr, List, .. } => {
            collect_expression_columns(Expr, columns);
            for item in List {
                collect_expression_columns(item, columns);
            }
        }
        ast::ExprKind::Between {
            Expr, Left, Right, ..
        } => {
            collect_expression_columns(Expr, columns);
            collect_expression_columns(Left, columns);
            collect_expression_columns(Right, columns);
        }
        _ => {}
    }
}

impl ConcreteSession {
    /// Parse, preprocess/build and optimize one SELECT, returning its real root plan ID.
    /// A fresh planner context is created for every call, matching Go's per-optimization reset.
    pub fn OptimizeRootPlanIDForTest(&self, sql: &str) -> SessionResult<i32> {
        let current_database = self.current_database();
        let info_schema = self.domain.info_schema();
        let mut statements = self.parse_with_pg_extensions(sql)?;
        if statements.len() != 1 || !statements[0].as_any().is::<ast::SelectStmt>() {
            return Err(SessionError::new(
                "plan-ID observation requires exactly one SELECT",
            ));
        }
        let statement = ast::NodeRef::new(statements.remove(0));
        let table_id = statement
            .with_node(|statement| {
                let select = statement.as_any().downcast_ref::<ast::SelectStmt>()?;
                let from = select.From.as_ref()?;
                let ast::ResultSetNode::TableSource(source) = from.TableRefs.Left.as_deref()?
                else {
                    return None;
                };
                let schema = if source.Source.Schema.L.is_empty() {
                    current_database.as_str()
                } else {
                    source.Source.Schema.L.as_str()
                };
                self.snapshot_table(&info_schema, schema, relation_name(&source.Source))
                    .map(|table| table.ID)
            })
            .flatten()
            .ok_or_else(|| SessionError::new("SELECT table is absent from infoschema"))?;
        let (row_count, stats_version) = estimated_table_stats(self.domain.as_ref(), table_id);
        let plan_context = plan_context_with_params(
            Arc::clone(&self.session_vars),
            &[],
            false,
            self.sql_dialect(),
        );
        let (mut builder, _) = astersql_planner_core::NewPlanBuilder()
            .withDataSourceProvider(Arc::new(SessionKVDataSourceProvider {
                row_count,
                stats_version,
            }))
            .Init(
                plan_context.clone(),
                info_schema,
                astersql_util_hint::NewQBHintHandler(None),
            );
        let mut logical = builder
            .buildResultSetNode(astersql_planner_core::context::TODO(), &statement, false)
            .map_err(|error| {
                session_error("build logical SELECT for plan-ID observation", error)
            })?;
        // Go Optimize tries the point-get fast path before general optimization.
        // Observe the ID of the actual operator, including its resolved schema.
        let fast_statement =
            statement
                .with_node(|node| {
                    let Some(select) = node.as_any().downcast_ref::<ast::SelectStmt>() else {
                        return false;
                    };
                    let table = select.From.as_ref().and_then(|from| {
                        match from.TableRefs.Left.as_deref() {
                            Some(ast::ResultSetNode::TableSource(source)) => Some(&source.Source),
                            _ => None,
                        }
                    });
                    select.lock_info.is_none()
                        && select.SelectIntoOpt.is_none()
                        && select.TableHints.is_empty()
                        && select.SelectStmtOpts.TableHints.is_empty()
                        && table.is_some_and(|table| {
                            table.IndexHints.is_empty() && table.PartitionNames.is_empty()
                        })
                })
                .unwrap_or(false);
        let stable_results = self
            .session_vars
            .GetSystemVar("tidb_enable_stable_result_mode")
            .is_some_and(|value| {
                matches!(value.to_ascii_lowercase().as_str(), "1" | "on" | "true")
            });
        if fast_statement
            && !stable_results
            && self.session_vars.SelectLimit == u64::MAX
            && self
                .session_vars
                .GetIsolationReadEngines()
                .contains(&kv::StoreType::TiKV)
            && !self.optimizer_fix_control_enabled(52592)
            && let Some(point) =
                astersql_planner_core::point_get_plan_runtime::TryFastIntegerPointGet(
                    &plan_context,
                    logical.as_ref(),
                )
        {
            return Ok(point.id());
        }
        plan_context.reset_plan_id();
        let (physical, _) = astersql_planner_core::DoOptimize(
            astersql_planner_core::context::TODO(),
            &plan_context,
            builder.GetOptFlag(),
            &mut logical,
        )
        .map_err(|error| session_error("optimize SELECT for plan-ID observation", error))?;
        Ok(physical.id())
    }

    /// Build and logically optimize one SELECT, then expose the IndexMerge
    /// candidates added by statistics derivation in the same digest shape as
    /// `casetest/indexmerge.getIndexMergePathDigest`.
    pub fn IndexMergePathDigestForTest(&self, sql: &str) -> SessionResult<String> {
        fn data_source_mut(
            plan: &mut dyn astersql_planner_core_operator_logicalop::LogicalPlan,
        ) -> Option<&mut astersql_planner_core_operator_logicalop::DataSource> {
            if plan
                .as_any()
                .is::<astersql_planner_core_operator_logicalop::DataSource>()
            {
                return plan
                    .as_any_mut()
                    .downcast_mut::<astersql_planner_core_operator_logicalop::DataSource>();
            }
            plan.Children_mut()
                .iter_mut()
                .find_map(|child| data_source_mut(child.as_mut()))
        }

        fn derive_stats(
            plan: &mut dyn astersql_planner_core_operator_logicalop::LogicalPlan,
        ) -> astersql_planner_core_operator_logicalop::Result<()> {
            for child in plan.Children_mut() {
                derive_stats(child.as_mut())?;
            }
            plan.DeriveStats(false)?;
            Ok(())
        }

        let current_database = self.current_database();
        let info_schema = self.domain.info_schema();
        let mut statements = parse(sql)?;
        if statements.len() != 1 || !statements[0].as_any().is::<ast::SelectStmt>() {
            return Err(SessionError::new(
                "IndexMerge observation requires exactly one SELECT",
            ));
        }
        let statement = ast::NodeRef::new(statements.remove(0));
        let table_id = statement
            .with_node(|statement| {
                let select = statement.as_any().downcast_ref::<ast::SelectStmt>()?;
                let from = select.From.as_ref()?;
                let ast::ResultSetNode::TableSource(source) = from.TableRefs.Left.as_deref()?
                else {
                    return None;
                };
                let schema = if source.Source.Schema.L.is_empty() {
                    current_database.as_str()
                } else {
                    source.Source.Schema.L.as_str()
                };
                self.snapshot_table(&info_schema, schema, relation_name(&source.Source))
                    .map(|table| table.ID)
            })
            .flatten()
            .ok_or_else(|| SessionError::new("SELECT table is absent from infoschema"))?;
        let (row_count, stats_version) = estimated_table_stats(self.domain.as_ref(), table_id);
        let plan_context = plan_context_with_params(
            Arc::clone(&self.session_vars),
            &[],
            false,
            self.sql_dialect(),
        );
        let (mut builder, _) = astersql_planner_core::NewPlanBuilder()
            .withDataSourceProvider(Arc::new(SessionKVDataSourceProvider {
                row_count,
                stats_version,
            }))
            .Init(
                plan_context.clone(),
                info_schema,
                astersql_util_hint::NewQBHintHandler(None),
            );
        let mut logical = builder
            .buildResultSetNode(astersql_planner_core::context::TODO(), &statement, false)
            .map_err(|error| {
                session_error("build logical SELECT for IndexMerge observation", error)
            })?;
        astersql_planner_core::LogicalOptimizeForTest(builder.GetOptFlag(), &mut logical)
            .map_err(|error| session_error("logically optimize IndexMerge observation", error))?;
        derive_stats(logical.as_mut())
            .map_err(|error| session_error("derive IndexMerge candidate statistics", error))?;
        let source = data_source_mut(logical.as_mut()).ok_or_else(|| {
            SessionError::new("logical SELECT has no DataSource after derivation")
        })?;
        // Go records the regular-path count before RecursiveDeriveStats because
        // that pipeline appends IndexMerge paths there. Rust's logical rules may
        // derive them earlier; the semantic discriminator is the populated
        // PartialAlternativeIndexPaths field, not insertion timing.
        let index_merge_paths = source
            .PossibleAccessPaths
            .iter()
            .filter(|path| !path.PartialAlternativeIndexPaths.is_empty())
            .collect::<Vec<_>>();
        if index_merge_paths.is_empty() {
            return Ok("[]".to_owned());
        }
        let eval = plan_context.GetExprCtx().GetEvalCtx();
        let mut paths = Vec::new();
        for path in index_merge_paths {
            let alternatives = path
                .PartialAlternativeIndexPaths
                .iter()
                .map(|branch| {
                    let members = branch
                        .iter()
                        .map(|alternative| {
                            let names = alternative
                                .iter()
                                .map(|single| {
                                    single
                                        .Index
                                        .as_ref()
                                        .expect("IndexMerge partial path must have an index")
                                        .Name
                                        .L
                                        .as_str()
                                })
                                .collect::<Vec<_>>();
                            if names.len() == 1 {
                                names[0].to_owned()
                            } else {
                                format!("{{{}}}", names.join(","))
                            }
                        })
                        .collect::<Vec<_>>();
                    format!("{{{}}}", members.join(","))
                })
                .collect::<Vec<_>>();
            let filters = path
                .TableFilters
                .iter()
                .map(|filter| {
                    filter.StringWithCtx(Some(eval), astersql_expression::errors::RedactLogDisable)
                })
                .collect::<Vec<_>>();
            paths.push(format!(
                "{{Idxs:[{}],TbFilters:[{}]}}",
                alternatives.join(","),
                filters.join(",")
            ));
        }
        Ok(format!("[{}]", paths.join(",")))
    }

    /// Return the effective memory quota and max-execution-time hints from the latest statement.
    pub fn LastStatementHintsForTest(&self) -> (i64, u64) {
        self.state.borrow().last_statement_hints_for_test
    }

    /// Parses, plans and executes one SELECT against the caller's canonical KV
    /// snapshot. The optimizer and statement-hint lifecycle share this
    /// session's exact `SessionVars`, so SET_VAR is visible during planning and
    /// restored before this call returns.
    /// 走完整计划+KV 路径执行 SELECT。
    pub fn ExecutePlannedKVSelect(
        &self,
        sql: &str,
        info_schema: Arc<dyn astersql_infoschema::infoschema::InfoSchema>,
        retriever: &dyn kv::Retriever,
    ) -> SessionResult<PlannedKVResult> {
        let current_database = self.current_database();
        self.session_vars.BeginTableCacheStatement();
        self.session_vars.StmtCtx.SetIgnoreCalcFoundRows(false);
        let mut statements = parse(sql)?;
        if statements.len() != 1 {
            return Err(SessionError::new(
                "planned KV SELECT requires exactly one statement",
            ));
        }
        let statement = statements.remove(0);
        self.register_statement_mdl(statement.as_ref())?;
        let info_schema = self.transaction_mdl_schema(info_schema);
        if !statement.as_any().is::<ast::SelectStmt>() {
            return Err(SessionError::new(
                "planned KV execution only supports SELECT",
            ));
        }
        let masked = self.check_masked_reads(statement.as_ref())?;
        if masked {
            self.session_vars.StmtCtx.SetRedactDiagnostics();
        }
        let lock_table_ids = self.check_select_lock_targets(statement.as_ref(), |db, table| {
            self.snapshot_table(&info_schema, db, table)
                .map(|info| (*info).clone())
        })?;
        self.session_vars
            .StmtCtx
            .SetLogicalPlanLockTableIDs(lock_table_ids);
        let guard = crate::hint_runtime::StartStatementHintsWithBindings(
            &self.session_vars,
            statement.as_ref(),
            sql,
            &mut *self.bindings.borrow_mut(),
        );
        let execution = (|| {
            let partial_ordered_index_for_topn_enabled =
                self.session_vars.IsPartialOrderedIndexForTopNEnabled();
            let new_expression = || {
                astersql_expression_exprstatic::NewExprContext(vec![
                    astersql_expression_exprstatic::WithEvalCtx(Arc::new(
                        astersql_expression_exprstatic::NewEvalContext(vec![
                            astersql_expression_exprstatic::WithEnableRedactLog(
                                self.plan_redact_log(),
                            ),
                        ]),
                    )),
                    astersql_expression_exprstatic::WithColumnIDAllocator(Arc::new(
                        SessionPlanColumnIDAllocator(Arc::clone(&self.session_vars)),
                    )),
                ])
            };
            let ranger_expression: Arc<dyn astersql_expression_exprctx::BuildContext> =
                Arc::new(new_expression());
            let build_expression: Arc<dyn astersql_expression_exprctx::BuildContext> =
                Arc::new(new_expression());
            let concrete_context = Arc::new(SessionPlanContext {
                plan_id: AtomicI32::new(0),
                ignore_explain_id_suffix: false,
                prepared_marker_offsets: Vec::new(),
                variables: Arc::clone(&self.session_vars),
                expression: new_expression(),
                build_pb: astersql_planner_core_base::BuildPBContext {
                    ExprCtx: build_expression,
                    Client: Some(Arc::new(SessionPushdownCapabilityClient)),
                    TiFlashFastScan: false,
                    TiFlashFineGrainedShuffleBatchSize: 0,
                    GroupConcatMaxLen: astersql_sessionctx_vardef::DefGroupConcatMaxLen,
                    InExplainStmt: false,
                    WarnHandler: None,
                    ExtraWarnghandler: None,
                },
                ranger: astersql_planner_core_base::RangerContext {
                    TypeCtx: astersql_expression::types::DefaultStmtNoWarningContext.clone(),
                    ErrCtx: astersql_expression::errctx::StrictNoWarningContext.clone(),
                    ExprCtx: ranger_expression,
                    RangeFallbackHandler: None,
                    PlanCacheTracker: None,
                    OptimizerFixControl: Default::default(),
                    UseCache: false,
                    RegardNULLAsPoint: true,
                    OptPrefixIndexSingleScan: false,
                },
                builtin_usage: astersql_planner_core_base::BuiltinFunctionUsageCounter::default(),
                stats_load_waiter: Some(Arc::new(SessionStatsSyncLoadAdapter::new_with_domain(
                    Arc::clone(&self.domain),
                ))),
            });
            let plan_context: astersql_planner_core_base::ContextRef = concrete_context;
            let statement = ast::NodeRef::new(statement);
            let table_id = statement
                .with_node(|statement| {
                    let select = statement.as_any().downcast_ref::<ast::SelectStmt>()?;
                    let from = select.From.as_ref()?;
                    let ast::ResultSetNode::TableSource(source) = from.TableRefs.Left.as_deref()?
                    else {
                        return None;
                    };
                    let schema = if source.Source.Schema.L.is_empty() {
                        current_database.as_str()
                    } else {
                        source.Source.Schema.L.as_str()
                    };
                    self.snapshot_table(&info_schema, schema, relation_name(&source.Source))
                        .map(|table| table.ID)
                })
                .flatten()
                .ok_or_else(|| {
                    SessionError::new("planned SELECT table is absent from infoschema")
                })?;
            let (row_count, stats_version) = estimated_table_stats(self.domain.as_ref(), table_id);
            let (mut builder, _) = astersql_planner_core::NewPlanBuilder()
                .withDataSourceProvider(Arc::new(SessionKVDataSourceProvider {
                    row_count,
                    stats_version,
                }))
                .Init(
                    plan_context.clone(),
                    info_schema,
                    astersql_util_hint::NewQBHintHandler(None),
                );
            let mut logical = builder
                .buildResultSetNode(astersql_planner_core::context::TODO(), &statement, false)
                .map_err(|error| session_error("build logical SELECT", error))?;
            plan_context.reset_plan_id();
            let (physical, cost) = astersql_planner_core::DoOptimize(
                astersql_planner_core::context::TODO(),
                &plan_context,
                builder.GetOptFlag(),
                &mut logical,
            )
            .map_err(|error| session_error("optimize SELECT", error))?;
            let physical = if masked {
                statement
                    .with_node(|node| self.physical_masking_projection(physical, node))
                    .ok_or_else(|| SessionError::new("planned SELECT AST is unavailable"))??
            } else {
                physical
            };
            let mut operators = Vec::new();
            collect_physical_operators(physical.as_ref(), &mut operators);
            let source =
                astersql_executor::physical_plan_runtime::KVRetrieverTableSource::New(retriever);
            let rows = astersql_executor::physical_plan_runtime::ExecutePhysicalPlan(
                physical.as_ref(),
                &source,
            )
            .map_err(|error| session_error("execute physical SELECT", error))?;
            Ok(PlannedKVResult {
                Rows: rows,
                Operators: operators,
                ScannedRows: source.ScannedRows(),
                Cost: cost,
                PartialOrderedIndexForTopNEnabledDuringPlanning:
                    partial_ordered_index_for_topn_enabled,
            })
        })();
        let restore = guard
            .Finish()
            .map_err(|error| session_error("restore planned SELECT SET_VAR hints", error));
        match (execution, restore) {
            (Ok(result), Ok(())) => Ok(result),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    pub(super) fn check_select_lock_targets(
        &self,
        statement: &dyn ast::Node,
        lookup: impl Fn(&str, &str) -> Option<astersql_meta_model::TableInfo>,
    ) -> SessionResult<HashSet<i64>> {
        if self.sql_dialect() != ast::SqlDialect::MySQL {
            return Ok(HashSet::new());
        }
        let (restricted, maintenance) = {
            let state = self.state.borrow();
            (state.in_restricted_sql, state.in_mview_maintenance)
        };
        astersql_planner_core::preprocess::check_select_lock_targets(
            Some(&self.session_vars),
            statement,
            &self.current_database(),
            lookup,
            restricted,
            maintenance,
        )
        .map_err(|error| SessionError::with_source(error.to_string(), error))
    }

    /// 预编译计划型 SELECT。
    pub fn PreparePlannedKVSelect(
        &self,
        sql: &str,
        info_schema: Arc<dyn astersql_infoschema::infoschema::InfoSchema>,
    ) -> SessionResult<u64> {
        self.session_vars.StmtCtx.SetIgnoreCalcFoundRows(false);
        let mut statements = self.parse_with_pg_extensions(sql)?;
        if statements.len() != 1 || !statements[0].as_any().is::<ast::SelectStmt>() {
            return Err(SessionError::new(
                "prepared planned KV execution requires exactly one SELECT",
            ));
        }
        self.check_select_lock_targets(statements[0].as_ref(), |db, table| {
            self.snapshot_table(&info_schema, db, table)
                .map(|info| (*info).clone())
        })?;
        let ast = ast::NodeRef::new(statements.remove(0));
        let markers = parameter_markers(sql);
        let parameter_count = markers.len();
        let mut statement = astersql_planner_core::PlanCacheStmt::<(), (), ()>::new(
            ast::misc::Prepared {
                stmt: sql.to_owned(),
                stmt_type: "Select".to_owned(),
            },
            sql,
        );
        statement.Params = markers;
        statement.SchemaVersion = info_schema.SchemaMetaVersion();
        statement.StmtDB = self.current_database();
        statement.StmtCacheable = true;

        let mut state = self.state.borrow_mut();
        let statement_id = state.next_prepared_id;
        state.next_prepared_id += 1;
        state.prepared_planned.insert(
            statement_id,
            PreparedPlannedKVSelect {
                Ast: ast,
                InfoSchema: info_schema,
                Statement: statement,
                ParameterCount: parameter_count,
            },
        );
        Ok(statement_id)
    }

    /// 执行已预编译的计划型 SELECT。
    pub fn ExecutePreparedPlannedKVSelectThroughAdapter(
        &self,
        statement_id: u64,
        parameters: &[astersql_types::datum::Datum],
    ) -> SessionResult<PreparedPlannedKVResult> {
        let sql = self
            .state
            .borrow()
            .prepared_planned
            .get(&statement_id)
            .map(|prepared| prepared.Statement.StmtText.clone())
            .ok_or_else(|| {
                SessionError::new(format!("unknown prepared statement {statement_id}"))
            })?;
        self.sql_killer.Reset();
        let normalized_sql = astersql_parser::NormalizeDigest(&sql).0;
        let mut compile_quota = self.begin_compile_memory_arbitration(&normalized_sql, true)?;
        let owner = Arc::new(super::SessionBoundAdapterOwner::new(self.clone()));
        owner
            .BindPreparedPlannedKVSelect(statement_id, parameters, 32, 1024)
            .map_err(|error| session_error("bind prepared physical SELECT", error))?;
        let (from_plan_cache, warnings, plan) = owner
            .PreparedResultMetadata()
            .ok_or_else(|| SessionError::new("prepared physical result metadata is missing"))?;
        let mut statement = owner
            .BuildPreparedExecStmt()
            .map_err(|error| session_error("build prepared ExecStmt", error))?;
        let _ru_failure = statement.StatementRUFailureGuard();
        #[cfg(test)]
        super::scan_adapter_runtime_test::statement_ru_post_compile(&statement)?;
        let field_types = statement
            .Plan
            .schema
            .iter()
            .map(|column| column.field_type.clone())
            .collect::<Vec<_>>();
        let columns = statement
            .OutputNames
            .iter()
            .map(|name| name.column_name.clone())
            .collect();
        // Physical optimization and ExecStmt construction have completed;
        // release compiler quota before any executor opens or reads KV.
        if let Some(quota) = &mut compile_quota {
            quota.release();
        }
        let mut tracker = NewTracker(LabelForSQLText, -1);
        self.init_statement_memory_tracker(&mut tracker, &normalized_sql, &Default::default())?;
        let mut memory = GlobalMemArbitrator().map(|arbitrator| RuntimeStatementMemoryTracker {
            tracker,
            arbitrator,
            exception: true,
        });
        let mut record_set = statement
            .Exec()
            .map_err(|error| session_error("execute prepared ExecStmt", error))?
            .ok_or_else(|| SessionError::new("prepared SELECT returned no result set"))?;
        let mut rows = Vec::new();
        let mut chunk = record_set.NewChunk();
        let read = (|| -> SessionResult<()> {
            loop {
                record_set
                    .Next(&mut chunk)
                    .map_err(|error| session_error("read prepared result", error))?;
                if let Some(memory) = &mut memory {
                    memory
                        .tracker
                        .Consume(chunk.MemoryUsage() - memory.tracker.BytesConsumed());
                    self.sql_killer
                        .HandleSignal()
                        .map_err(|error| SessionError::new(error.to_string()))?;
                }
                if chunk.NumRows() == 0 {
                    break;
                }
                for index in 0..chunk.NumRows() {
                    let row = chunk.GetRow(index);
                    let values = field_types
                        .iter()
                        .enumerate()
                        .map(|(column, field_type)| {
                            astersql_executor::physical_plan_runtime::datum_to_result_value(
                                row.GetDatum(column, field_type),
                            )
                            .map_err(|error| session_error("convert prepared result", error))
                        })
                        .collect::<SessionResult<Vec<_>>>()?;
                    rows.push(astersql_executor_sortexec::Row(values));
                }
            }
            Ok(())
        })();
        let session_terminal = self.statement_ru_scope_depth.get() != 0;
        let terminal = super::typed_adapter_bridge::finish_adapter_read(
            &statement,
            record_set.as_mut(),
            read,
            session_terminal,
        );
        if let Some(memory) = &mut memory {
            memory.exception = terminal.is_err();
        }
        terminal?;
        if session_terminal {
            *self.statement_ru_pending.borrow_mut() =
                Some(super::typed_adapter_bridge::PendingStatementRU {
                    statement,
                    record_set: Some(record_set),
                    _failure: _ru_failure,
                });
        }
        Ok(PreparedPlannedKVResult {
            Rows: rows,
            Columns: columns,
            FromPlanCache: from_plan_cache,
            Warnings: warnings,
            Plan: plan,
        })
    }

    /// 执行已预编译的计划型 SELECT。
    pub fn ExecutePreparedPlannedKVSelect(
        &self,
        statement_id: u64,
        parameters: &[astersql_types::datum::Datum],
        retriever: &dyn kv::Retriever,
    ) -> SessionResult<PreparedPlannedKVResult> {
        let mut planned = self.PlanPreparedPlannedKVSelect(statement_id, parameters)?;
        let columns = planned
            .Plan
            .schema()
            .Columns
            .iter()
            .map(|column| column.OrigName.clone())
            .collect();
        let source =
            astersql_executor::physical_plan_runtime::KVRetrieverTableSource::New(retriever);
        let mut rows = astersql_executor::physical_plan_runtime::ExecutePhysicalPlan(
            planned.Plan.as_ref(),
            &source,
        )
        .map_err(|error| session_error("execute prepared physical SELECT", error))?;
        rows.truncate(usize::try_from(planned.SelectLimit).unwrap_or(usize::MAX));
        self.FinishPreparedKVPhysicalPlan(&mut planned, source.ScannedRows());
        Ok(PreparedPlannedKVResult {
            Rows: rows,
            Columns: columns,
            FromPlanCache: planned.FromPlanCache,
            Warnings: planned.Warnings,
            Plan: planned.Snapshot,
        })
    }

    /// Bind parameters, restore or optimize the canonical physical plan, and
    /// decide cache admission without accessing KV rows.
    pub fn PlanPreparedPlannedKVSelect(
        &self,
        statement_id: u64,
        parameters: &[astersql_types::datum::Datum],
    ) -> SessionResult<PreparedKVPhysicalPlan> {
        let current_database = self.current_database();
        self.session_vars.BeginTableCacheStatement();
        self.session_vars
            .StmtCtx
            .PlanCacheTracker
            .SetCacheType(astersql_sessionctx_stmtctx::PlanCacheType::SessionPrepared);
        self.session_vars.StmtCtx.PlanCacheTracker.EnablePlanCache();
        self.session_vars.StmtCtx.SetIgnoreCalcFoundRows(false);
        let warning_start = self.session_vars.StmtCtx.GetWarnings().len();
        let (prepared_ast, prepared_schema) = self
            .state
            .borrow()
            .prepared_planned
            .get(&statement_id)
            .map(|prepared| (prepared.Ast.clone(), Arc::clone(&prepared.InfoSchema)))
            .ok_or_else(|| {
                SessionError::new(format!("unknown prepared statement {statement_id}"))
            })?;
        prepared_ast
            .with_node(|node| self.register_statement_mdl(node))
            .ok_or_else(|| SessionError::new("prepared SELECT AST is unavailable"))??;
        let planning_schema = self.transaction_mdl_schema(prepared_schema);
        let sc = &self.session_vars.StmtCtx;
        sc.MaskingPolicyChecks.lock().unwrap().clear();
        let masked = prepared_ast
            .with_node(|node| self.check_masked_reads(node))
            .ok_or_else(|| SessionError::new("prepared SELECT AST is unavailable"))??;
        if masked {
            sc.SetRedactDiagnostics();
        }
        let checks = sc.MaskingPolicyChecks.lock().unwrap().clone();
        // Rebind role-dependent expressions for every hit, before borrowing the
        // session state for the remainder of physical planning.
        let mut bindings = HashMap::new();
        for check in &checks {
            let Some(policy) = planning_schema
                .MaskingPolicyByTableColumn(check.TableID, check.ColumnID)
                .map_err(|e| SessionError::new(e.to_string()))?
            else {
                return Err(SessionError::new("masking policy changed during planning"));
            };
            if policy.id != check.PolicyID {
                return Err(SessionError::new("masking policy changed during planning"));
            }
            bindings.insert(
                (check.TableID, check.ColumnID),
                self.session_policy(&policy.expression)?,
            );
        }
        let lock_table_ids = prepared_ast
            .with_node(|node| {
                self.check_select_lock_targets(node, |db, table| {
                    self.snapshot_table(&planning_schema, db, table)
                        .map(|info| (*info).clone())
                })
            })
            .ok_or_else(|| SessionError::new("prepared SELECT AST is unavailable"))??;
        let mut state = self.state.borrow_mut();
        let prepared = state
            .prepared_planned
            .get_mut(&statement_id)
            .ok_or_else(|| {
                SessionError::new(format!("unknown prepared statement {statement_id}"))
            })?;
        if parameters.len() != prepared.ParameterCount {
            return Err(SessionError::new(format!(
                "prepared statement expects {} parameters, got {}",
                prepared.ParameterCount,
                parameters.len()
            )));
        }

        let (table_id, table_db, table_name) = prepared
            .Ast
            .with_node(|statement| {
                let select = statement.as_any().downcast_ref::<ast::SelectStmt>()?;
                let from = select.From.as_ref()?;
                let ast::ResultSetNode::TableSource(source) = from.TableRefs.Left.as_deref()?
                else {
                    return None;
                };
                let schema = if source.Source.Schema.L.is_empty() {
                    current_database.as_str()
                } else {
                    source.Source.Schema.L.as_str()
                };
                self.snapshot_table(&planning_schema, schema, relation_name(&source.Source))
                    .map(|table| (table.ID, schema.to_owned(), table.Name.O.clone()))
            })
            .flatten()
            .ok_or_else(|| SessionError::new("prepared SELECT table is absent from infoschema"))?;

        let isolation = self.session_vars.GetIsolationReadEngines();
        let key_context = astersql_planner_core::PlanCacheKeyContext {
            // Go keys plans by the matched account, including its host pattern.
            user_name: self.login_user.clone().unwrap_or_default(),
            host_name: self.authenticated_host.clone().unwrap_or_default(),
            current_database,
            latest_schema_version: if self.mdl_tables.borrow().is_empty() {
                prepared.InfoSchema.SchemaMetaVersion()
            } else { self.domain.info_schema().SchemaMetaVersion() },
            statement_read_only: true,
            partition_prune_mode: match self.session_vars.PartitionPruneMode {
                astersql_sessionctx_variable::session::PartitionPruneMode::Static => "static",
                astersql_sessionctx_variable::session::PartitionPruneMode::Dynamic => "dynamic",
                astersql_sessionctx_variable::session::PartitionPruneMode::StaticOnly => {
                    "static-only"
                }
                astersql_sessionctx_variable::session::PartitionPruneMode::DynamicOnly => {
                    "dynamic-only"
                }
                astersql_sessionctx_variable::session::PartitionPruneMode::StaticButPrepareDynamic => {
                    "static-prepare-dynamic"
                }
            }
            .to_owned(),
            isolation_read_engines:
                astersql_planner_core::PlanCacheIsolationReadEngines {
                    tidb: isolation.contains(&kv::StoreType::TiDB),
                    tikv: isolation.contains(&kv::StoreType::TiKV),
                    tiflash: isolation.contains(&kv::StoreType::TiFlash),
                },
            select_limit: self
                .session_vars
                .GetSystemVar(astersql_sessionctx_vardef::SQLSelectLimit)
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(self.session_vars.SelectLimit),
            autocommit: self.session_vars.IsAutocommit(),
            in_transaction: self.session_vars.InTxn(),
            connection_charset: self
                .session_vars
                .GetSystemVar(astersql_sessionctx_vardef::CharacterSetConnection)
                .unwrap_or_else(|| "utf8mb4".to_owned()),
            connection_collation: self
                .session_vars
                .GetSystemVar(astersql_sessionctx_vardef::CollationConnection)
                .unwrap_or_else(|| "utf8mb4_bin".to_owned()),
            allow_uninitialized_schema_version_for_test: prepared.Statement.SchemaVersion == 0,
            ..Default::default()
        };
        let key_result = astersql_planner_core::NewPlanCacheKey(&key_context, &prepared.Statement)
            .map_err(|error| session_error("build prepared plan-cache key", error))?;
        let cache_key = key_result
            .key
            .as_ref()
            .ok_or_else(|| SessionError::new(key_result.reason.clone()))?;
        let plan_context = plan_context_with_params_and_explain(
            Arc::clone(&self.session_vars),
            parameters,
            true,
            false,
            false,
            Some(Arc::clone(&self.domain)),
            Some(
                prepared
                    .Statement
                    .Params
                    .iter()
                    .map(|marker| marker.offset)
                    .collect(),
            ),
            self.sql_dialect(),
        );
        let parameter_types = parameters
            .iter()
            .map(|parameter| {
                let mut field_type = astersql_parser_types::NewFieldType(
                    astersql_parser_mysql::r#type::TypeUnspecified,
                );
                astersql_expression::types::InferParamTypeFromDatum(parameter, &mut field_type);
                field_type
            })
            .collect::<Vec<_>>();
        let instance_key = crate::plan_cache_runtime::dialect_plan_cache_key(
            self.sql_dialect(),
            cache_key.AsBytes(),
        );
        let cached_value = if self.session_vars.StmtCtx.IgnoreCalcFoundRows() {
            None
        } else {
            self.instance_plan_cache
                .Get(&instance_key, &parameter_types)
                .filter(|value| value.masking_policy_checks == checks)
        };
        let from_plan_cache = cached_value.is_some();

        let (mut physical, cost) = if from_plan_cache {
            // A shared physical plan can hit even on the first EXECUTE in this session.
            if self.sql_dialect() != ast::SqlDialect::PostgreSQL {
                self.check_cached_select_privilege(&table_db, &table_name)?;
            }
            let physical = cached_value
                .as_ref()
                .expect("cache state checked")
                .Plan
                .as_ref()
                .expect("cached value must contain a plan")
                .restore(plan_context.clone())
                .map_err(|error| session_error("restore cached physical plan", error))?;
            let mut scans = Vec::new();
            super::typed_adapter_bridge::collect_table_scans(physical.as_ref(), &mut scans);
            if scans.iter().any(|scan| scan.IsPartition) {
                // Go rebuilds cached partition ranges and physical partition IDs for the
                // current parameters. Re-optimizing this canonical subtree preserves that
                // contract until every typed cached scan can rebuild its partition topology.
                let (row_count, stats_version) =
                    estimated_table_stats(self.domain.as_ref(), table_id);
                let (mut builder, _) = astersql_planner_core::NewPlanBuilder()
                    .withDataSourceProvider(Arc::new(SessionKVDataSourceProvider {
                        row_count,
                        stats_version,
                    }))
                    .Init(
                        plan_context.clone(),
                        Arc::clone(&planning_schema),
                        astersql_util_hint::NewQBHintHandler(None),
                    );
                let mut logical = builder
                    .buildResultSetNode(
                        astersql_planner_core::context::TODO(),
                        &prepared.Ast,
                        false,
                    )
                    .map_err(|error| session_error("rebuild cached partition SELECT", error))?;
                plan_context.reset_plan_id();
                astersql_planner_core::DoOptimize(
                    astersql_planner_core::context::TODO(),
                    &plan_context,
                    builder.GetOptFlag(),
                    &mut logical,
                )
                .map_err(|error| session_error("optimize cached partition SELECT", error))?
            } else {
                (physical, 0.0)
            }
        } else {
            let (row_count, stats_version) = estimated_table_stats(self.domain.as_ref(), table_id);
            let (mut builder, _) = astersql_planner_core::NewPlanBuilder()
                .withDataSourceProvider(Arc::new(SessionKVDataSourceProvider {
                    row_count,
                    stats_version,
                }))
                .Init(
                    plan_context.clone(),
                    Arc::clone(&planning_schema),
                    astersql_util_hint::NewQBHintHandler(None),
                );
            let mut logical = builder
                .buildResultSetNode(astersql_planner_core::context::TODO(), &prepared.Ast, false)
                .map_err(|error| session_error("build prepared logical SELECT", error))?;
            plan_context.reset_plan_id();
            astersql_planner_core::DoOptimize(
                astersql_planner_core::context::TODO(),
                &plan_context,
                builder.GetOptFlag(),
                &mut logical,
            )
            .map_err(|error| session_error("optimize prepared SELECT", error))?
        };

        if !bindings.is_empty() {
            use astersql_planner_core_operator_physicalop::{BatchPointGetPlan, PointGetPlan};
            let point = if physical.as_any().is::<PointGetPlan>() {
                physical.as_any_mut().downcast_mut::<PointGetPlan>()
            } else {
                physical
                    .as_any_mut()
                    .downcast_mut::<BatchPointGetPlan>()
                    .map(|batch| &mut batch.PointGetPlan)
            };
            if let Some(point) = point {
                let mut table = point
                    .TblInfo
                    .clone()
                    .ok_or_else(|| SessionError::new("PointGet has no TableInfo"))?;
                table.Columns = point.Columns.clone();
                for (offset, column) in table.Columns.iter_mut().enumerate() {
                    column.Offset = offset as _;
                }
                let mut masks = Vec::with_capacity(table.Columns.len());
                for column in &table.Columns {
                    let Some(expr) = bindings.get(&(table.ID, column.ID)) else {
                        masks.push(None);
                        continue;
                    };
                    if matches!(&expr.Kind,ast::ExprKind::Column(c) if c.Name.L == column.Name.L) {
                        masks.push(None);
                        continue;
                    }
                    let ctx = point.GetCtx().GetExprCtx();
                    let mask = astersql_planner_core::PlannerBuildSimpleExpr(
                        ctx,
                        expr,
                        vec![
                            astersql_expression::WithTableInfo("", &table),
                            astersql_expression::WithDisableConstantFolding(),
                        ],
                    )
                    .map_err(|e| SessionError::new(e.to_string()))?;
                    let ty = mask.GetType(ctx.GetEvalCtx());
                    use astersql_parser_mysql::r#type::{HasNotNullFlag, TypeFloat};
                    if !ty.Equal(&column.FieldType)
                        || column.GetType() == TypeFloat
                        || HasNotNullFlag(ty.GetFlag()) != HasNotNullFlag(column.GetFlag())
                    {
                        return Err(SessionError::new(
                            "masking result requires a different column representation",
                        ));
                    }
                    masks.push(Some(mask));
                }
                point.MaskingExprs = if masks.iter().all(Option::is_none) {
                    vec![]
                } else {
                    masks
                };
            }
        }
        if let Some(value) = &cached_value {
            astersql_planner_core::RestoreCachedLockTargets(&self.session_vars.StmtCtx, value);
        } else {
            self.session_vars
                .StmtCtx
                .SetLogicalPlanLockTableIDs(lock_table_ids);
        }
        let mut snapshot = ProcessPlanSnapshot::default();
        collect_process_plan_snapshot(physical.as_ref(), &mut snapshot)?;
        let ranges_fit_quota = physical_plan_cache_ranges_fit_quota(
            physical.as_ref(),
            self.session_vars.RangeMaxSize,
        )?;
        let plan_cacheable = physical_plan_noncacheable_reason(physical.as_ref()).is_none();
        if !from_plan_cache
            && !ranges_fit_quota
            && self.session_vars.StmtCtx.PlanCacheTracker.UseCache()
        {
            self.session_vars
                .StmtCtx
                .RecordRangeFallback(self.session_vars.RangeMaxSize);
        }
        let range_cacheable = from_plan_cache
            || (plan_cacheable
                && ranges_fit_quota
                && self.session_vars.StmtCtx.PlanCacheTracker.UseCache());
        let select_limit = self
            .session_vars
            .GetSystemVar(astersql_sessionctx_vardef::SQLSelectLimit)
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(self.session_vars.SelectLimit);
        let pending_cache = if !from_plan_cache
            && range_cacheable
            && !self.session_vars.StmtCtx.IgnoreCalcFoundRows()
        {
            match astersql_planner_core_operator_physicalop::CachedPlan::try_capture(
                physical.as_ref(),
            ) {
                Ok(cached_plan) => {
                    let cache_value = astersql_planner_core::NewPlanCacheValue(
                        &prepared.Statement,
                        cache_key,
                        key_result.binding,
                        cached_plan,
                        physical.output_names(),
                        &parameter_types,
                        &astersql_util_hint::StmtHints::default(),
                        astersql_planner_core::PlanCacheValueBuildInfo {
                            masking_policy_checks: checks,
                            plan_memory_usage: physical.memory_usage(),
                            lock_table_ids: self.session_vars.StmtCtx.LogicalPlanLockTableIDs(),
                            ..Default::default()
                        },
                    );
                    Some((instance_key, cache_value))
                }
                Err(error) => {
                    let reason = error.to_string();
                    self.session_vars
                        .StmtCtx
                        .PlanCacheTracker
                        .SetSkipPlanCache(&reason);
                    None
                }
            }
        } else {
            None
        };
        let warnings = self
            .session_vars
            .StmtCtx
            .GetWarnings()
            .into_iter()
            .skip(warning_start)
            .map(|warning| {
                warning
                    .Err
                    .map_or_else(|| warning.Level, |error| error.to_string())
            })
            .collect::<Vec<_>>();
        let sql_text = prepared.Statement.StmtText.clone();
        state.last_plan_from_cache = from_plan_cache;
        if masked {
            snapshot.IndexRanges.fill("?".to_owned());
        }
        state.process_plan_snapshot = Some(snapshot.clone());
        drop(state);
        let physical = if masked {
            prepared_ast
                .with_node(|node| self.physical_masking_projection(physical, node))
                .ok_or_else(|| SessionError::new("prepared SELECT AST is unavailable"))??
        } else {
            physical
        };
        let _ = cost;
        Ok(PreparedKVPhysicalPlan {
            Plan: physical,
            FromPlanCache: from_plan_cache,
            Warnings: warnings,
            Snapshot: snapshot,
            SelectLimit: select_limit,
            SQLText: sql_text,
            CachedValue: cached_value,
            PendingCache: pending_cache,
        })
    }

    /// Finalize the cache entry and runtime metrics after the caller has
    /// executed the planned KV scan. Lazy adapters call this on result close.
    pub fn FinishPreparedKVPhysicalPlan(
        &self,
        planned: &mut PreparedKVPhysicalPlan,
        scanned_rows: usize,
    ) {
        if let Some(cached) = planned.CachedValue.as_ref() {
            let scanned = i64::try_from(scanned_rows).unwrap_or(i64::MAX);
            cached.UpdateRuntimeInfo(scanned, scanned, 0);
        } else if let Some((key, value)) = planned.PendingCache.take() {
            let _ = self.instance_plan_cache.Put(key, value);
        }
    }

    /// 上一语句计划是否命中缓存。
    pub fn LastPlanFromCache(&self) -> bool {
        self.state.borrow().last_plan_from_cache
    }

    /// 返回进程列表用计划快照。
    pub fn ProcessPlanSnapshot(&self) -> Option<ProcessPlanSnapshot> {
        self.state.borrow().process_plan_snapshot.clone()
    }
}

impl ConcreteSession {
    /// Append to the same bounded statistics queue used by SQL and direct planning.
    pub fn AppendNeededStatsLoadItem(
        &self,
        task: astersql_statistics_handle_syncload::NeededItemTask,
        timeout: Duration,
    ) -> SessionResult<()> {
        self.stats_sync_load
            .loader
            .AppendNeededItem(task, timeout)
            .map_err(|error| session_error("append needed statistics item", error))
    }

    /// Optimize an already parsed SELECT on this session's real Domain. The
    /// caller owns the statement boundary and must reset it before each call.
    pub fn OptimizeParsedSelect(
        &mut self,
        statement: &ast::NodeRef,
    ) -> SessionResult<Box<dyn astersql_planner_core_base::PhysicalPlan>> {
        let is_select = statement
            .with_node(|node| node.as_any().is::<ast::SelectStmt>())
            .unwrap_or(false);
        if !is_select {
            return Err(SessionError::new(
                "direct SELECT planning requires a SELECT AST",
            ));
        }
        // RequestLoadStats installs the wait after ResetContextOfStmt cleared it.
        let max_time = self.state.borrow().last_statement_hints_for_test.1;
        let inner = Rc::get_mut(&mut self.inner)
            .ok_or_else(|| SessionError::new("cannot plan a shared session"))?;
        let variables = Arc::get_mut(&mut inner.session_vars).ok_or_else(|| {
            SessionError::new("cannot plan while a previous statement is retained")
        })?;
        let wait = variables.StatsLoadSyncWait.load(Ordering::Acquire).max(0) as u64;
        let wait = if max_time > 0 {
            wait.min(max_time)
        } else {
            wait
        };
        variables.StmtCtx.StatsLoad.Timeout = Duration::from_millis(wait);
        // Go buildLogicalPlan starts a new allocation sequence for this AST.
        variables.PlanColumnID.store(0, Ordering::SeqCst);
        let plan_context = plan_context_with_params_and_explain(
            Arc::clone(&self.session_vars),
            &[],
            false,
            false,
            false,
            Some(Arc::clone(&self.domain)),
            None,
            self.sql_dialect(),
        );
        let (mut builder, _) = astersql_planner_core::NewPlanBuilder()
            .withDataSourceProvider(Arc::new(SessionDomainDataSourceProvider {
                domain: Arc::clone(&self.domain),
            }))
            .Init(
                plan_context.clone(),
                self.domain.info_schema(),
                astersql_util_hint::NewQBHintHandler(None),
            );
        let mut logical = builder
            .buildResultSetNode(astersql_planner_core::context::TODO(), statement, false)
            .map_err(|error| session_error("build parsed SELECT", error))?;
        // Go's normal SELECT optimization enables both statistics rules in
        // adjustOptimizationFlags, independently of the builder's rewrite flags.
        let mut flags = builder.GetOptFlag();
        if !self.session_vars.InRestrictedSQL {
            flags |= astersql_planner_core_rule::FLAG_COLLECT_PREDICATE_COLUMNS_POINT
                | astersql_planner_core_rule::FLAG_SYNC_WAIT_STATS_LOAD_POINT;
        }
        let (physical, _) = astersql_planner_core::DoOptimize(
            astersql_planner_core::context::TODO(),
            &plan_context,
            flags,
            &mut logical,
        )
        .map_err(|error| session_error("optimize parsed SELECT", error))?;
        Ok(physical)
    }
}

impl astersql_executor::select::StatementContextRuntime for ConcreteSession {
    type Statement = ast::NodeRef;
    type Error = SessionError;

    fn reset_statement_context(&mut self, statement: &Self::Statement) -> SessionResult<()> {
        if !statement
            .with_node(|node| node.as_any().is::<ast::SelectStmt>())
            .unwrap_or(false)
        {
            return Err(SessionError::new(
                "direct SELECT context reset requires a SELECT AST",
            ));
        }
        let inner = Rc::get_mut(&mut self.inner)
            .ok_or_else(|| SessionError::new("cannot reset a shared session"))?;
        let variables = Arc::get_mut(&mut inner.session_vars)
            .ok_or_else(|| SessionError::new("cannot reset while a statement plan is retained"))?;
        variables
            .FinishHintStatement()
            .map_err(|error| session_error("restore statement hint variables", error))?;
        variables.RestoreScalarSubQueries(Vec::new());
        let timezone = variables.StmtCtx.TimeZone();
        if !variables.StmtCtx.Reset() {
            return Err(SessionError::new("statement context is in use"));
        }
        variables.StmtCtx.SetTimeZone(timezone);
        variables.StmtCtx.TaskID.store(
            astersql_sessionctx_stmtctx::AllocateTaskID(),
            Ordering::Release,
        );
        variables.StmtCtx.InSelectStmt = true;
        variables.StmtCtx.MemSensitive = true;
        let mode = astersql_parser_mysql::r#const::GetSQLMode(&inner.state.borrow().sql_mode)
            .map_err(|error| session_error("parse SELECT sql_mode", error))?;
        variables.StmtCtx.SetTypeFlags(
            variables
                .StmtCtx
                .TypeFlags()
                .WithTruncateAsWarning(true)
                .WithIgnoreZeroInDate(true)
                .WithIgnoreInvalidDateErr(mode.HasAllowInvalidDatesMode()),
        );
        variables.StmtCtx.CTEStorageMap = None;
        variables.StmtCtx.InRestrictedSQL = variables.InRestrictedSQL;
        variables.StmtCtx.SetUseDynamicPruneMode(
            variables.PartitionPruneMode
                == astersql_sessionctx_variable::session::PartitionPruneMode::Dynamic,
        );
        variables
            .StmtCtx
            .SetEnableTiKVShortCircuitExpression(variables.EnableTiKVShortCircuitExpression());
        variables.ResetRelevantOptVarsAndFixes(false);
        inner.cte_scopes.borrow_mut().clear();
        inner.sql_killer.Reset();
        statement.with_node(|node| {
            let select = node
                .as_any()
                .downcast_ref::<ast::SelectStmt>()
                .expect("validated SELECT");
            variables.StmtCtx.NotFillCache = !select.SelectStmtOpts.SQLCache;
            inner.state.borrow_mut().current_warnings.clear();
            let guard = crate::hint_runtime::StartStatementHints(variables, node, None);
            inner.state.borrow_mut().last_statement_hints_for_test = (
                guard.EffectiveHints().MemQuotaQuery,
                guard.EffectiveHints().MaxExecutionTime,
            );
        });
        Ok(())
    }
}

impl ConcreteSession {
    /// Infer direct casts and DML target-column parameter constraints.
    /// Offsets refer to the unchanged engine SQL, including repeated markers.
    pub fn protocol_integer_parameter_types(&self, sql: &str) -> SessionResult<Vec<u32>> {
        self.protocol_parameter_types(sql, &[])
    }
    pub fn protocol_parameter_types(&self, sql: &str, supplied: &[u32]) -> SessionResult<Vec<u32>> {
        let markers = parameter_markers(sql);
        let mut oids = vec![0; markers.len()];
        if self.sql_dialect() == ast::SqlDialect::PostgreSQL {
            for (oid, supplied) in oids.iter_mut().zip(supplied) {
                if matches!(
                    *supplied,
                    16 | 17
                        | 1700
                        | 21
                        | 25
                        | 1042
                        | 1043
                        | 700
                        | 701
                        | 1082
                        | 1083
                        | 1114
                        | 1184
                        | 1186
                        | 114
                        | 3802
                        | 2950
                        | 1007
                        | 1005
                        | 1021
                        | 1022
                        | 1231
                        | 1001
                        | 1182
                        | 1183
                        | 1115
                        | 1185
                        | 1187
                        | 2951
                        | 199
                        | 3807
                        | 1016
                        | 1000
                        | 1009
                        | 1014
                        | 1015
                ) {
                    *oid = *supplied;
                }
            }
        }
        if self.sql_dialect() != ast::SqlDialect::PostgreSQL || markers.is_empty() {
            return Ok(oids);
        }
        struct Constraints(Vec<(usize, u32)>, Vec<usize>, Vec<(usize, u32)>, Vec<usize>);
        impl ast::ExprNodeVisitor for Constraints {
            fn Enter(&mut self, input: &ast::ExprNode) -> (ast::ExprNode, bool) {
                // This task binds the int4 LAG/LEAD overload only. Offset
                // is int4 and value/default share that fixed identity at Parse.
                if let ast::ExprKind::WindowFunction { Name, Args, .. } = &input.Kind
                    && matches!(Name.to_ascii_lowercase().as_str(), "lag" | "lead")
                {
                    for arg in Args {
                        let mut arg = arg;
                        while let ast::ExprKind::Parentheses(inner) = &arg.Kind {
                            arg = inner;
                        }
                        if let ast::ExprKind::ParamMarker { Offset } = arg.Kind {
                            self.3.push(Offset);
                        }
                    }
                }
                // Bare OID0 parameters acquire the fixed argument identity at Parse.
                // The three-argument date_trunc source is timestamptz and its zone
                // is text. Supplied identities remain source types.
                if let ast::ExprKind::Function {
                    FnName,
                    Schema,
                    Args,
                } = &input.Kind
                    && matches!(FnName.L.as_str(), "substr" | "substring" | "date_trunc")
                    && (Schema.L.is_empty() || Schema.L == "pg_catalog")
                    && (2..=3).contains(&Args.len())
                {
                    for (position, arg) in Args.iter().enumerate() {
                        let mut source = arg;
                        while let ast::ExprKind::Parentheses(inner) = &source.Kind {
                            source = inner;
                        }
                        if let ast::ExprKind::ParamMarker { Offset } = source.Kind {
                            self.0.push((
                                Offset,
                                if position == 0 || (FnName.L == "date_trunc" && position == 2) {
                                    25
                                } else if FnName.L == "date_trunc" {
                                    if Args.len() == 3 { 1184 } else { 1114 }
                                } else {
                                    23
                                },
                            ));
                        }
                    }
                }
                // Keep a supplied source identity when checking the one fixed
                // bigint signature; never infer it from a later Bind value.
                if let ast::ExprKind::Function {
                    FnName,
                    Schema,
                    Args,
                    ..
                } = &input.Kind
                    && FnName.L == "int8not"
                    && (Schema.L.is_empty() || Schema.L == "pg_catalog")
                    && Args.len() == 1
                    && let ast::ExprKind::ParamMarker { Offset } = Args[0].Kind
                {
                    self.1.push(Offset);
                }
                // Preserve source identity for the fixed floating signatures;
                // numeric inputs convert only when evaluated.
                if let ast::ExprKind::Function {
                    FnName,
                    Schema,
                    Args,
                    ..
                } = &input.Kind
                    && matches!(FnName.L.as_str(), "float4abs" | "float8abs" | "numeric_abs")
                    && (Schema.L.is_empty() || Schema.L == "pg_catalog")
                    && Args.len() == 1
                    && let ast::ExprKind::ParamMarker { Offset } = Args[0].Kind
                {
                    self.2.push((
                        Offset,
                        match FnName.L.as_str() {
                            "float4abs" => 700,
                            "numeric_abs" => 1700,
                            _ => 701,
                        },
                    ));
                }
                if let ast::ExprKind::Cast {
                    Expr,
                    FunctionType,
                    Tp,
                    ..
                } = &input.Kind
                {
                    let oid = match FunctionType {
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Float4) =>
                        {
                            1021
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Float8) =>
                        {
                            1022
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Numeric) =>
                        {
                            1231
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Bytea) =>
                        {
                            1001
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Int2) =>
                        {
                            1005
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Bool) =>
                        {
                            1000
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Varchar) =>
                        {
                            1015
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Bpchar) =>
                        {
                            1014
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Text) =>
                        {
                            1009
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Int4) =>
                        {
                            1007
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Time) =>
                        {
                            1183
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Timestamp) =>
                        {
                            1115
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Jsonb) =>
                        {
                            3807
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Json) =>
                        {
                            199
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Uuid) =>
                        {
                            2951
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Interval) =>
                        {
                            1187
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Timestamptz) =>
                        {
                            1185
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Date) =>
                        {
                            1182
                        }
                        _ if Tp.PostgreSQLArrayElement()
                            == Some(astersql_parser_types::PostgreSQLArrayElement::Int8) =>
                        {
                            1016
                        }
                        _ if Tp.GetFlag() & astersql_parser_mysql::r#type::IsBooleanFlag != 0 => 16,
                        ast::CastFunctionType::PostgreSQLInt2 => 21,
                        ast::CastFunctionType::PostgreSQLInt4 => 23,
                        ast::CastFunctionType::PostgreSQLInt8 => 20,
                        ast::CastFunctionType::PostgreSQLNumeric => 1700,
                        ast::CastFunctionType::PostgreSQLFloat4 => 700,
                        ast::CastFunctionType::PostgreSQLFloat8 => 701,
                        _ if Tp.PostgreSQLTextOid().is_some() => Tp.PostgreSQLTextOid().unwrap(),
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypeDuration => 1083,
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypeDatetime => 1114,
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypePgInt4Range => 3904,
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypePgNumRange => 3906,
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypePgUuid => 2950,
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypePgJson => 114,
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypePgJsonb => 3802,
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypePgInterval => 1186,
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypePgTimestampTz => {
                            1184
                        }
                        _ if Tp.GetType() == astersql_parser_mysql::r#type::TypeVarString => 25,
                        _ => 0,
                    };
                    let mut source = Expr.as_ref();
                    while let ast::ExprKind::Parentheses(inner) = &source.Kind {
                        source = inner;
                    }
                    if oid != 0
                        && let ast::ExprKind::ParamMarker { Offset } = source.Kind
                    {
                        self.0.push((Offset, oid));
                    }
                }
                (input.clone(), false)
            }
            fn Leave(&mut self, input: &ast::ExprNode) -> (ast::ExprNode, bool) {
                (input.clone(), true)
            }
        }
        let statements = self.parse_with_pg_extensions(sql)?;
        let (_, array_oids) = super::pg_array::analyze(sql, &statements, Some(supplied))?;
        let (_, record_oids) =
            super::pg_record::analyze_in_session(self, &statements, Some(supplied))?;
        for (oid, inferred) in oids.iter_mut().zip(record_oids) {
            if inferred != 0 {
                *oid = inferred;
            }
        }
        for (oid, inferred) in oids.iter_mut().zip(array_oids) {
            if inferred != 0 {
                *oid = inferred;
            }
        }
        let mut constraints = Constraints(Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for statement in &statements {
            // SELECT retains its explicit-cast policy. DML direct markers
            // are constrained by the target schema, even without RETURNING.
            if let Some(select) = statement.as_any().downcast_ref::<ast::SelectStmt>() {
                for field in &select.Fields.Fields {
                    if let Some(expression) = &field.Expr {
                        let _ = expression.Accept(&mut constraints);
                    }
                }
                // FROM function arguments carry the same explicit-cast constraints
                // as projections, even when Bind has supplied no value yet.
                fn from_constraints(node: &ast::ResultSetNode, constraints: &mut Constraints) {
                    match node {
                        ast::ResultSetNode::TableSource(source) => {
                            if let Some(call) = &source.FunctionSource {
                                let _ = call.Accept(constraints);
                            }
                        }
                        ast::ResultSetNode::Join(join) => {
                            for child in join.Left.iter().chain(join.Right.iter()) {
                                from_constraints(child, constraints);
                            }
                        }
                    }
                }
                if let Some(from) = &select.From {
                    for child in from
                        .TableRefs
                        .Left
                        .iter()
                        .chain(from.TableRefs.Right.iter())
                    {
                        from_constraints(child, &mut constraints);
                    }
                }
                for expression in select.Where.iter().chain(select.Having.iter()) {
                    let _ = expression.Accept(&mut constraints);
                }
                for item in select.GroupBy.iter().chain(&select.OrderBy) {
                    let _ = item.Expr.Accept(&mut constraints);
                }
            } else if let Some(insert) = statement.as_any().downcast_ref::<ast::InsertStmt>() {
                constraints
                    .0
                    .extend(self.insert_parameter_constraints(insert)?);
                for expression in insert.Lists.iter().flatten().chain(
                    insert
                        .Returning
                        .iter()
                        .filter_map(|field| field.Expr.as_ref()),
                ) {
                    let _ = expression.Accept(&mut constraints);
                }
            } else if let Some(update) = statement.as_any().downcast_ref::<ast::UpdateStmt>()
                && update.From.is_none()
            {
                constraints
                    .0
                    .extend(self.update_parameter_constraints(update)?);
                for expression in update
                    .List
                    .iter()
                    .map(|assignment| &assignment.Expr)
                    .chain(update.Where.iter())
                    .chain(
                        update
                            .Returning
                            .iter()
                            .filter_map(|field| field.Expr.as_ref()),
                    )
                {
                    let _ = expression.Accept(&mut constraints);
                }
            }
        }
        for offset in constraints.3 {
            if let Ok(index) = markers.binary_search_by_key(&offset, |marker| marker.offset) {
                let source = supplied.get(index).copied().unwrap_or(0);
                if !matches!(source, 0 | 21 | 23) {
                    return Err(SessionError::with_source(
                        "LAG/LEAD requires int4-compatible arguments",
                        astersql_errors::SharedError::new(super::pg_array::PgArrayError {
                            state: "42883",
                            message: "LAG/LEAD requires int4-compatible arguments".into(),
                            position: None,
                        }),
                    ));
                }
                if oids[index] == 0 {
                    oids[index] = 23;
                }
            }
        }
        for (offset, oid) in constraints.0 {
            if let Ok(index) = markers.binary_search_by_key(&offset, |marker| marker.offset) {
                // A cast constrains an unknown parameter; an explicit protocol
                // identity remains the source type of that cast.
                if oids[index] == 0 {
                    oids[index] = oid;
                }
            }
        }
        for offset in constraints.1 {
            if let Ok(index) = markers.binary_search_by_key(&offset, |marker| marker.offset) {
                let source = supplied.get(index).copied().unwrap_or(0);
                if !matches!(source, 0 | 21 | 23 | 20) {
                    return Err(SessionError::new(
                        "PostgreSQL int8not requires a bigint argument",
                    ));
                }
                oids[index] = if source == 0 { 20 } else { source };
            }
        }
        for (offset, target) in constraints.2 {
            if let Ok(index) = markers.binary_search_by_key(&offset, |marker| marker.offset) {
                let source = supplied.get(index).copied().unwrap_or(0);
                if !(matches!(source, 0 | 21 | 23 | 20 | 1700)
                    || (target != 1700 && source == 700)
                    || (target == 701 && source == 701))
                {
                    let name = if target == 1700 {
                        "numeric_abs"
                    } else if target == 700 {
                        "float4abs"
                    } else {
                        "float8abs"
                    };
                    return Err(SessionError::with_source(
                        format!("PostgreSQL {name} requires an implicitly convertible argument"),
                        astersql_errors::SharedError::new(super::pg_array::PgArrayError {
                            state: "42883",
                            message: format!(
                                "function {name} does not exist for this argument type"
                            ),
                            position: None,
                        }),
                    ));
                }
                oids[index] = if source == 0 { target } else { source };
            }
        }
        Ok(oids)
    }
}

/// Reject hidden names on the AST before casts, folding, or runtime shortcuts.
pub(super) fn validate_function_visibility(
    statements: &[Box<dyn ast::Node>],
    dialect: ast::SqlDialect,
    registered: &[String],
) -> SessionResult<()> {
    struct Visibility {
        registered: HashSet<String>,
        dialect: ast::SqlDialect,
        hidden: Option<String>,
        validation_error: Option<SessionError>,
    }
    impl ast::Visitor for Visibility {
        fn enter(&mut self, node: &dyn ast::Node) -> bool {
            if self.dialect == ast::SqlDialect::PostgreSQL
                && let Some(expr) = node.as_any().downcast_ref::<ast::ExprNode>()
                && let Err(error) = super::relational_value::pg_groups_window_spec(expr)
                    .and_then(|_| super::relational_value::pg_offset_window_signature(expr))
                    .and_then(|_| super::relational_value::pg_conditional_collation(expr))
            {
                self.validation_error.get_or_insert(error);
            }
            if let Some(ast::ExprNode {
                Kind:
                    ast::ExprKind::Function {
                        FnName,
                        Args,
                        Schema,
                    },
                ..
            }) = node.as_any().downcast_ref::<ast::ExprNode>()
            {
                // PG extrema are special expressions; the MySQL SQL surface
                // retains its two-argument minimum independently of the helper.
                if matches!(FnName.L.as_str(), "greatest" | "least") {
                    if self.dialect == ast::SqlDialect::PostgreSQL {
                        if Args.is_empty() {
                            self.validation_error.get_or_insert_with(|| {
                                super::relational_value::pg_bytea_input_error(
                                    "42601",
                                    "GREATEST/LEAST requires an expression",
                                )
                            });
                        }
                    } else if Args.len() < 2 {
                        self.validation_error.get_or_insert_with(|| {
                            let error = astersql_util_dbterror::ClassExpression
                                .NewStd(astersql_errno::errcode::ErrWrongParamcountToNativeFct)
                                .GenWithStackByArgs(&[FnName.L.as_str().into()]);
                            SessionError::with_source(error.to_string(), error)
                        });
                    }
                }
                // Reject empty CONCAT before row evaluation, including empty results
                // and prepared statements. The dialect owns the error identity.
                if FnName.L == "concat" && Args.is_empty() {
                    if self.dialect == ast::SqlDialect::PostgreSQL {
                        let expression = node
                            .as_any()
                            .downcast_ref::<ast::ExprNode>()
                            .expect("function AST");
                        self.validation_error.get_or_insert_with(|| {
                            super::function_diagnostics::no_matching_function(expression, &[])
                        });
                    } else {
                        self.validation_error.get_or_insert_with(|| {
                            let error = astersql_util_dbterror::ClassExpression
                                .NewStd(astersql_errno::errcode::ErrWrongParamcountToNativeFct)
                                .GenWithStackByArgs(&["concat".into()]);
                            SessionError::with_source(error.to_string(), error)
                        });
                    }
                    return true;
                }
                // These MySQL-only names use the existing registry's arity contract
                // before row evaluation. Preserve Go's native error identity so the
                // worker's established Query/Prepare diagnostic bridge can retain it.
                if self.dialect == ast::SqlDialect::MySQL
                    && matches!(
                        FnName.L.as_str(),
                        "abs"
                            | "ifnull"
                            | "date_format"
                            | "json_extract"
                            | "soundex"
                            | "tidb_version"
                            | "version"
                    )
                    && astersql_expression::formal_registry::funcs
                        .get(&FnName.L)
                        .is_some_and(|class| class.verifyArgsByCount(Args.len()).is_err())
                {
                    self.validation_error.get_or_insert_with(|| {
                        let error = astersql_util_dbterror::ClassExpression
                            .NewStd(astersql_errno::errcode::ErrWrongParamcountToNativeFct)
                            .GenWithStackByArgs(&[if FnName.L == "ifnull" {
                                "IFNULL"
                            } else {
                                FnName.L.as_str()
                            }
                            .into()]);
                        SessionError::with_source(error.to_string(), error)
                    });
                    return true;
                }
                // Commit 7edadccc73e only registers the parser-visible spatial
                // names. Until a concrete expression class is present, Go's
                // newFunctionImpl returns ErrFunctionNotExists with the current
                // database qualified name; reject at this session-owned boundary
                // so execution does not collapse it into the generic 1105 path.
                let unavailable_geometry = self.dialect == ast::SqlDialect::MySQL
                    && astersql_parser_ast::functions::IsGeometryFunctionName(&FnName.L)
                    && !self.registered.contains(&FnName.O)
                    && !astersql_expression::formal_registry::funcs.contains_key(&FnName.L)
                    && !astersql_expression::formal_registry::extensionFuncs
                        .contains_key(&FnName.L);
                if unavailable_geometry {
                    self.hidden.get_or_insert_with(|| FnName.L.clone());
                    return true;
                }
                // Zero-argument calls have no input-type resolution to defer.
                // Session-owned PostgreSQL kernels remain outside the MySQL table.
                let unknown_zero_argument = self.dialect == ast::SqlDialect::PostgreSQL
                    && Args.is_empty()
                    && !self.registered.contains(&FnName.O)
                    && !astersql_expression::formal_registry::funcs.contains_key(&FnName.L)
                    && !astersql_expression::formal_registry::extensionFuncs
                        .contains_key(&FnName.L)
                    && !matches!(
                        FnName.L.as_str(),
                        "numeric_abs"
                            | "float4abs"
                            | "float8abs"
                            | "int2not"
                            | "int4not"
                            | "int8not"
                            | "current_schema"
                            | "current_database"
                            | "current_catalog"
                    );
                // PG conditional/extrema syntax is never a schema-qualified
                // ordinary function, even when the schema is pg_catalog.
                let qualified_special_expression = self.dialect == ast::SqlDialect::PostgreSQL
                    && matches!(FnName.L.as_str(), "coalesce" | "greatest" | "least")
                    && !Schema.L.is_empty();
                if qualified_special_expression && matches!(FnName.L.as_str(), "greatest" | "least")
                {
                    let expression = node
                        .as_any()
                        .downcast_ref::<ast::ExprNode>()
                        .expect("function AST");
                    let types = Args
                        .iter()
                        .map(|arg| match &arg.Kind {
                            ast::ExprKind::Cast { Tp, .. } => Tp.GetType(),
                            _ => astersql_parser_mysql::r#type::TypeNull,
                        })
                        .collect::<Vec<_>>();
                    self.validation_error.get_or_insert_with(|| {
                        super::function_diagnostics::no_matching_function(expression, &types)
                    });
                    return true;
                }
                if self.dialect == ast::SqlDialect::PostgreSQL
                    && matches!(
                        FnName.L.as_str(),
                        "ifnull" | "date_format" | "json_extract" | "tidb_version"
                    )
                {
                    let expression = node
                        .as_any()
                        .downcast_ref::<ast::ExprNode>()
                        .expect("function AST");
                    let error = super::function_diagnostics::exclusive_function_error(expression);
                    self.validation_error.get_or_insert(error);
                    return true;
                }
                if unknown_zero_argument
                    || qualified_special_expression
                    || !astersql_expression::formal_registry::FunctionVisibleInDialect(
                        &FnName.L,
                        self.dialect,
                    )
                {
                    self.hidden.get_or_insert_with(|| FnName.L.clone());
                    return true;
                }
            }
            false
        }
        fn leave(&mut self, _: &dyn ast::Node) -> bool {
            true
        }
    }
    let mut visitor = Visibility {
        registered: registered.iter().cloned().collect(),
        dialect,
        hidden: None,
        validation_error: None,
    };
    for statement in statements {
        statement.accept(&mut visitor);
    }
    if let Some(error) = visitor.validation_error {
        return Err(error);
    }
    if let Some(name) = visitor.hidden {
        let message = format!("function {name} does not exist");
        if dialect == ast::SqlDialect::PostgreSQL {
            return Err(SessionError::with_source(
                message.clone(),
                astersql_errors::SharedError::new(super::pg_array::PgArrayError {
                    state: "42883",
                    message,
                    position: None,
                }),
            ));
        }
        let error = super::function_diagnostics::MysqlHiddenFunction(name);
        return Err(SessionError::with_source(
            message,
            astersql_errors::SharedError::new(error),
        ));
    }
    Ok(())
}

impl ConcreteSession {
    /// These native functions reject arity during parsing, before the normal
    /// statement diagnostic lifecycle. Retain their actual normalized error for
    /// SHOW WARNINGS, as Go ParseSQL/ExecuteStmt do with StmtCtx.AppendError.
    pub(super) fn record_mysql_function_parse_error(&self, error: &SessionError) {
        if self.sql_dialect() != ast::SqlDialect::MySQL {
            return;
        }
        let warning = SessionWarning::from_error(&error.clone().into_shared());
        if !matches!(warning.code, 1582 | 1305) {
            return;
        }
        let mut state = self.state.borrow_mut();
        state.current_warnings.clear();
        state.last_warnings = vec![SessionWarning::error_with_code(
            warning.code,
            warning.message,
        )];
    }
}
