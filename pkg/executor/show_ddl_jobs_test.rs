// Copyright 2026 AsterSQL.
// Copyright 2024 PingCAP, Inc.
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

// DDL job comments 单元测试：核对 analyze / reorg / DXF / cloud 注释语义。

use crate::show_ddl_jobs::{
    AnalyzeState, DDLAction, DDLJob, DDLRuntimeConfig, ReorgMeta, ReorgType, SubJob,
    showCommentsFromJob, showCommentsFromSubjob,
};

fn runtime_config(next_gen: bool) -> DDLRuntimeConfig {
    DDLRuntimeConfig {
        next_gen,
        ru_version: 1,
        default_reorg_worker_count: 4,
        default_reorg_batch_size: 256,
        default_reorg_max_write_speed: 0,
    }
}

fn add_index_job() -> DDLJob {
    DDLJob {
        id: 0,
        schema_name: String::new(),
        table_name: String::new(),
        schema_id: 0,
        table_id: 0,
        row_count: 0,
        start_ts: 0,
        real_start_ts: 0,
        action: DDLAction {
            name: "add index".into(),
            is_add_index: true,
            ..DDLAction::default()
        },
        schema_state: String::new(),
        state: String::new(),
        query: String::new(),
        binlog_info: None,
        rename_new_table_name: None,
        reorg_meta: None,
        sub_jobs: Vec::new(),
        may_need_reorg: true,
        ru: 0.0,
    }
}

#[test]
fn ddl_job_ru_comments_follow_next_gen_ru_v2_and_terminal_state_gates() {
    let mut job = add_index_job();
    job.action = DDLAction::default();
    job.may_need_reorg = false;
    job.state = "synced".into();
    job.ru = 12.345;

    let mut config = runtime_config(true);
    config.ru_version = 2;
    assert_eq!(showCommentsFromJob(&job, &config), "RU=12.35");

    job.reorg_meta = Some(ReorgMeta {
        analyze_state: AnalyzeState::Running,
        ..reorg_meta(ReorgType::None)
    });
    assert_eq!(showCommentsFromJob(&job, &config), "analyzing, RU=12.35");

    config.ru_version = 1;
    assert_eq!(showCommentsFromJob(&job, &config), "analyzing");
    config.ru_version = 2;
    job.state = "done".into();
    assert_eq!(showCommentsFromJob(&job, &config), "analyzing");
    job.state = "synced".into();
    job.ru = 0.0;
    assert_eq!(showCommentsFromJob(&job, &config), "analyzing");
}

fn reorg_meta(reorg_type: ReorgType) -> ReorgMeta {
    ReorgMeta {
        analyze_state: AnalyzeState::None,
        reorg_type,
        is_dist_reorg: false,
        use_cloud_storage: false,
        concurrency: 4,
        batch_size: 256,
        max_write_speed: 0,
        target_scope: String::new(),
        max_node_count: 0,
    }
}

/// Port of Go TestShowCommentsFromJob: preserve labels, ordering, and default suppression.
#[test]
fn ddl_job_comments_match_go_reorg_label_matrix() {
    let config = runtime_config(false);
    let mut job = add_index_job();
    assert_eq!(showCommentsFromJob(&job, &config), "");

    job.reorg_meta = Some(reorg_meta(ReorgType::Txn("txn".into())));
    assert_eq!(showCommentsFromJob(&job, &config), "txn");

    job.reorg_meta.as_mut().unwrap().is_dist_reorg = true;
    assert_eq!(showCommentsFromJob(&job, &config), "txn");

    job.reorg_meta.as_mut().unwrap().reorg_type = ReorgType::TxnMerge("txn-merge".into());
    assert_eq!(showCommentsFromJob(&job, &config), "txn-merge");

    let meta = job.reorg_meta.as_mut().unwrap();
    meta.reorg_type = ReorgType::Ingest("ingest".into());
    assert_eq!(showCommentsFromJob(&job, &config), "ingest, DXF");

    job.reorg_meta.as_mut().unwrap().use_cloud_storage = true;
    assert_eq!(showCommentsFromJob(&job, &config), "ingest, DXF, cloud");

    job.reorg_meta.as_mut().unwrap().max_node_count = 5;
    assert_eq!(
        showCommentsFromJob(&job, &config),
        "ingest, DXF, cloud, max_node_count=5"
    );

    let meta = job.reorg_meta.as_mut().unwrap();
    meta.max_node_count = 0;
    meta.concurrency = 8;
    meta.batch_size = 1024;
    meta.max_write_speed = 1024 * 1024;
    assert_eq!(
        showCommentsFromJob(&job, &config),
        "ingest, DXF, cloud, thread=8, batch_size=1024, max_write_speed=1048576"
    );

    let meta = job.reorg_meta.as_mut().unwrap();
    meta.concurrency = config.default_reorg_worker_count;
    meta.batch_size = config.default_reorg_batch_size;
    meta.max_write_speed = config.default_reorg_max_write_speed;
    assert_eq!(showCommentsFromJob(&job, &config), "ingest, DXF, cloud");

    job.reorg_meta.as_mut().unwrap().target_scope = "background".into();
    assert_eq!(
        showCommentsFromJob(&job, &config),
        "ingest, DXF, cloud, service_scope=background"
    );
}

#[test]
fn ddl_job_comments_preserve_analyze_and_next_gen_semantics() {
    let mut job = add_index_job();
    let mut meta = reorg_meta(ReorgType::Ingest("ingest".into()));
    meta.analyze_state = AnalyzeState::Running;
    meta.is_dist_reorg = true;
    meta.use_cloud_storage = true;
    job.reorg_meta = Some(meta);

    assert_eq!(
        showCommentsFromJob(&job, &runtime_config(false)),
        "analyzing, ingest, DXF, cloud"
    );
    assert_eq!(
        showCommentsFromJob(&job, &runtime_config(true)),
        "analyzing"
    );
}

/// 验证子作业注释在 DXF+cloud、仅 ingest、以及 next_gen 关闭注释三种场景下的文案。
#[test]
fn ddl_subjob_comments_preserve_ingest_dxf_cloud_semantics() {
    let sub_job = SubJob {
        action: DDLAction {
            name: "add index".into(),
            is_add_index: true,
            ..DDLAction::default()
        },
        schema_state: "write reorganization".into(),
        row_count: 42,
        real_start_ts: 10,
        state: "running".into(),
        // Ingest：索引回填走外部摄取路径（相对事务内回填）。
        reorg_type: ReorgType::Ingest("ingest".into()),
    };
    let config = runtime_config(false);
    let mut no_reorg = sub_job.clone();
    no_reorg.reorg_type = ReorgType::None;
    assert_eq!(showCommentsFromSubjob(&no_reorg, false, false, &config), "");
    assert_eq!(
        showCommentsFromSubjob(&sub_job, true, false, &config),
        "ingest, DXF"
    );
    assert_eq!(
        showCommentsFromSubjob(&sub_job, true, true, &config),
        "ingest, DXF, cloud"
    );
    assert_eq!(
        showCommentsFromSubjob(&sub_job, false, true, &config),
        "ingest"
    );
    assert_eq!(
        showCommentsFromSubjob(
            &sub_job,
            true,
            true,
            &DDLRuntimeConfig {
                // next_gen 架构下子作业不再展示这些运维标签。
                next_gen: true,
                ..config
            }
        ),
        ""
    );
}

mod lower_bound {
    use super::{add_index_job, runtime_config};
    use crate::show_ddl_jobs::*;
    use astersql_meta::{self as meta, LastJobIterator as _};
    use astersql_planner_core::{InfoSchemaDDLExtractor, Predicate, PredicateValue};
    use std::collections::HashSet;

    const FIRST: i64 = 1_000_000;
    type Error = meta::errors::Error;

    struct Backend;
    struct History(meta::HLastJobIterator);

    impl LastJobIterator<DDLJob, Error> for History {
        fn get_last_jobs(
            &mut self,
            count: usize,
            mut cache: Vec<DDLJob>,
        ) -> Result<Vec<DDLJob>, Error> {
            cache.clear();
            for row in self.0.get_last_jobs(count)? {
                let mut job = add_index_job();
                job.id = row.id;
                job.schema_name = row.schema_name;
                job.table_name = row.table_name;
                job.state = "synced".into();
                job.query = "create table target (a int)".into();
                job.action = DDLAction {
                    name: "create table".into(),
                    ..Default::default()
                };
                if job.id == FIRST + 3 {
                    job.action.name = "multi-schema change".into();
                    job.action.is_multi_schema_change = true;
                    job.sub_jobs.push(SubJob {
                        action: DDLAction {
                            name: "add column".into(),
                            ..Default::default()
                        },
                        schema_state: "public".into(),
                        row_count: 0,
                        real_start_ts: 0,
                        state: "synced".into(),
                        reorg_type: ReorgType::None,
                    });
                }
                cache.push(job);
            }
            Ok(cache)
        }
    }

    impl ShowDDLJobsBackend for Backend {
        type Context = ();
        type Error = Error;
        type Session = ();
        type Transaction = meta::Mutator;
        type Time = u64;
        type Role = ();
        type HistoryIterator = History;
        fn open_base(&mut self, _: &()) -> Result<(), Error> {
            unreachable!()
        }
        fn close_base(&mut self) -> Result<(), Error> {
            unreachable!()
        }
        fn max_chunk_size(&self) -> usize {
            50
        }
        fn default_history_job_count(&self) -> usize {
            50
        }
        fn runtime_config(&self) -> DDLRuntimeConfig {
            runtime_config(false)
        }
        fn get_system_session(&mut self) -> Result<(), Error> {
            unreachable!()
        }
        fn release_system_session(&mut self, _: ()) {
            unreachable!()
        }
        fn new_transaction(&mut self, _: &mut ()) -> Result<(), Error> {
            unreachable!()
        }
        fn transaction(&mut self, _: &mut (), _: bool) -> Result<meta::Mutator, Error> {
            unreachable!()
        }
        fn set_in_transaction(&mut self, _: &mut (), _: bool) {
            unreachable!()
        }
        fn running_jobs(&mut self, _: &()) -> Result<Vec<DDLJob>, Error> {
            let mut job = add_index_job();
            job.id = FIRST;
            job.state = "running".into();
            Ok(vec![job])
        }
        fn history_iterator(
            &mut self,
            m: meta::Mutator,
            schemas: HashSet<String>,
            tables: HashSet<String>,
            min: i64,
        ) -> Result<History, Error> {
            m.get_last_history_ddl_jobs_iterator_with_filter(schemas, tables, min)
                .map(History)
        }
        fn schema_name_by_id(&self, _: i64) -> Option<String> {
            None
        }
        fn table_name_by_id(&self, _: i64) -> Option<String> {
            None
        }
        fn timestamp_to_time(&self, ts: u64) -> u64 {
            ts
        }
    }

    struct Reader;
    impl DDLPrivilegeChecker<()> for Reader {
        fn request_verification(&self, _: &[()], schema: &str, table: &str) -> bool {
            schema == "ddl_job_bound" && table == "target"
        }
    }

    #[derive(Default)]
    struct Rows(Vec<[Option<String>; 13]>);
    impl ShowDDLChunk for Rows {
        type Time = u64;
        fn grow_and_reset(&mut self, _: usize) {
            self.0.clear();
        }
        fn capacity(&self) -> usize {
            50
        }
        fn append_i64(&mut self, column: usize, value: i64) {
            if column == 0 {
                self.0.push(Default::default());
            }
            self.append_string(column, &value.to_string());
        }
        fn append_string(&mut self, column: usize, value: &str) {
            self.0.last_mut().unwrap()[column] = Some(value.into());
        }
        fn append_time(&mut self, column: usize, value: &u64) {
            self.append_string(column, &value.to_string());
        }
        fn append_null(&mut self, _: usize) {}
    }

    fn retrieve(predicates: &[Predicate], corrupt: bool) -> DDLJobRetriever<History, u64, ()> {
        let mut m = meta::new_mutator(meta::kv::Transaction::default(), vec![]);
        for id in FIRST..=FIRST + 3 {
            m.add_history_ddl_job_public(
                &meta::model::Job {
                    id,
                    schema_name: "ddl_job_bound".into(),
                    table_name: if id == FIRST + 2 { "other" } else { "target" }.into(),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        }
        if corrupt {
            m.txn
                .hset(b"DDLJobHistory", &FIRST.to_be_bytes(), b"invalid job JSON")
                .unwrap();
        }
        let mut ex = InfoSchemaDDLExtractor::default();
        assert_eq!(ex.ExtractPredicates(predicates), predicates);
        let mut retriever = DDLJobRetriever {
            runningJobs: vec![],
            historyJobIter: None,
            cursor: 0,
            activeRoles: vec![],
            cacheJobs: vec![],
            TZLoc: 0,
            extractor: Some((&ex).into()),
        };
        retriever.initial(&mut Backend, m, &()).unwrap();
        retriever
    }

    fn history(
        predicates: &[Predicate],
        corrupt: bool,
        restricted: bool,
        keep: impl Fn(&DDLJob) -> bool,
    ) -> Result<Rows, Error> {
        let mut retriever = retrieve(predicates, corrupt);
        let jobs = retriever
            .historyJobIter
            .as_mut()
            .unwrap()
            .get_last_jobs(50, vec![])?;
        let mut rows = Rows::default();
        let checker: Option<&dyn DDLPrivilegeChecker<()>> =
            if restricted { Some(&Reader) } else { None };
        for job in jobs.iter().filter(|job| keep(job)) {
            retriever.appendJobToChunk(&Backend, &mut rows, job, checker, false);
        }
        Ok(rows)
    }

    #[test]
    fn test_info_schema_ddl_jobs_job_id_lower_bound() {
        use Predicate::{Eq, Ge, Or};
        use PredicateValue::{F64, I64, String};
        let ge = |n| Ge("job_id".into(), I64(FIRST + n));
        let table = |name: &str| Eq("table_name".into(), String(name.into()));
        let db = Eq("db_name".into(), String("ddl_job_bound".into()));
        for (extra, min, name, disjunction) in [
            (vec![], 0, "", false),
            (vec![table("target"), ge(1)], 1, "target", false),
            (vec![table("other"), ge(1)], 1, "other", false),
            (vec![ge(3)], 3, "", false),
            (vec![ge(4)], 4, "", false),
            (vec![ge(0), ge(1)], 1, "", false),
            (vec![Or(vec![ge(3), table("other")])], 3, "", true),
            (vec![Ge("job_id".into(), F64(1000001.5))], 2, "", false),
            (
                vec![Ge("job_id".into(), String("1000001".into()))],
                1,
                "",
                false,
            ),
        ] {
            let mut predicates = vec![db.clone()];
            predicates.extend(extra);
            let keep = |job: &DDLJob| {
                (job.id >= FIRST + min && (name.is_empty() || job.table_name == name))
                    || (disjunction && job.table_name == "other")
            };
            for restricted in [false, true] {
                let expected = history(&[], false, restricted, keep).unwrap();
                assert_eq!(
                    history(&predicates, false, restricted, keep).unwrap().0,
                    expected.0
                );
            }
        }
        for (predicates, expected) in [
            (vec![db, table("target"), ge(1)], vec![3, 3, 1]),
            (
                vec![Eq("db_name".into(), String("missing".into())), ge(1)],
                vec![],
            ),
            (vec![ge(4)], vec![]),
            (vec![ge(3)], vec![3, 3]),
            (vec![ge(1)], vec![3, 3, 2, 1]),
        ] {
            let rows = history(&predicates, true, false, |_| true).unwrap();
            let ids: Vec<_> = rows
                .0
                .iter()
                .map(|row| row[0].as_ref().unwrap().parse::<i64>().unwrap() - FIRST)
                .collect();
            assert_eq!(ids, expected);
        }
        assert!(history(&[], true, false, |_| true).is_err());
        for offset in [0, 1] {
            let r = retrieve(
                &[Eq("state".into(), String("running".into())), ge(offset)],
                false,
            );
            assert!(r.historyJobIter.is_none());
            assert_eq!(r.runningJobs.len(), 1);
            assert_eq!(r.runningJobs[0].id >= FIRST + offset, offset == 0);
        }
    }
}
