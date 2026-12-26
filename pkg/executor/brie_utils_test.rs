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

// BRIE DDL 拆批工具的单元测试。
//
// 用会在多表时返回 entry too large 的 mock 上下文，验证
// `splitBatchCreateTable` 递归二分后按原始顺序完成建表，且
// `mergeQuerys` 拼接结果正确。

use crate::brie::{databaseInfo, tableInfo, taskContext};
use crate::brie_test::{MockRuntime, new_brie_glue_for_test};
use crate::show::{ConstructResultOfShowCreateDatabase, CreateDatabaseInput};
use astersql_table_tables::tables::SequenceInfo;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::brie_utils::{
    BRIECreateDatabase, BRIECreateTable, BRIECreateTables, BrieDDLContext, mergeQuerys,
    showRestoredCreateDatabase, showRestoredCreateTable, splitBatchCreateTable,
};

/// 模拟 DDL 上下文：多表时报 entry too large，单表则记入 completed。
struct SplitContext {
    restore_schema: Option<String>,
    observed: Vec<Option<String>>,
    query: Option<String>,
    foreign_keys: bool,
    completed: Vec<String>,
    created_databases: Vec<String>,
    batch_queries: Vec<(String, Vec<String>, String)>,
    rendered_databases: Vec<String>,
    max_batch_size: usize,
    render_table_error: Option<String>,
    create_table_error: Option<String>,
    batch_error: Option<String>,
}

impl Default for SplitContext {
    fn default() -> Self {
        Self {
            query: None,
            restore_schema: None,
            observed: Vec::new(),
            foreign_keys: false,
            completed: Vec::new(),
            created_databases: Vec::new(),
            batch_queries: Vec::new(),
            rendered_databases: Vec::new(),
            max_batch_size: 1,
            render_table_error: None,
            create_table_error: None,
            batch_error: None,
        }
    }
}

impl BrieDDLContext for SplitContext {
    fn replace_restore_schema(&mut self, target: Option<String>) -> Option<String> {
        std::mem::replace(&mut self.restore_schema, target)
    }
    type Database = String;
    type Table = String;
    type CreateTableOption = String;
    type Error = String;

    fn render_create_database(&mut self, database: &String) -> Result<String, String> {
        Ok(format!("CREATE DATABASE `{database}`"))
    }
    fn render_create_table(&mut self, database: &str, table: &String) -> Result<String, String> {
        if let Some(error) = self.render_table_error.clone() {
            return Err(error);
        }
        self.rendered_databases.push(database.into());
        Ok(format!("CREATE TABLE `{table}`"))
    }
    fn ensure_default_charset(&mut self, database: &mut String) {
        database.push_str(":default-charset");
    }
    fn query_string(&self) -> Option<String> {
        self.query.clone()
    }
    fn set_query_string(&mut self, query: Option<String>) {
        self.query = query;
    }
    fn foreign_key_checks(&self) -> bool {
        self.foreign_keys
    }
    fn set_foreign_key_checks(&mut self, enabled: bool) {
        self.foreign_keys = enabled;
    }
    fn create_database_on_exist_error(&mut self, database: String) -> Result<(), String> {
        self.created_databases.push(database);
        Ok(())
    }
    fn create_table_on_exist_ignore(
        &mut self,
        _: &str,
        table: String,
        _: &[String],
    ) -> Result<(), String> {
        self.observed.push(self.restore_schema.clone());
        if let Some(error) = self.create_table_error.clone() {
            return Err(error);
        }
        self.completed.push(table);
        Ok(())
    }
    fn batch_create_tables_on_exist_ignore(
        &mut self,
        schema: &str,
        tables: &[String],
        _: &[String],
    ) -> Result<(), String> {
        self.observed.push(self.restore_schema.clone());
        self.batch_queries.push((
            schema.to_owned(),
            tables.to_vec(),
            self.query.clone().unwrap_or_default(),
        ));
        if let Some(error) = self.batch_error.clone() {
            return Err(error);
        }
        if tables.len() > self.max_batch_size {
            Err("entry too large".into())
        } else {
            self.completed.extend_from_slice(tables);
            Ok(())
        }
    }
    fn is_entry_or_transaction_too_large(&self, error: &String) -> bool {
        error == "entry too large"
    }
}

#[test]
/// 三表批量创建应递归拆到单表，completed 顺序与输入一致。
fn brie_batch_create_recursively_splits_and_preserves_query_order() {
    let tables = vec!["t1".to_owned(), "t2".to_owned(), "t3".to_owned()];
    let queries = vec![
        "CREATE TABLE `t1`".to_owned(),
        "CREATE TABLE `t2`".to_owned(),
        "CREATE TABLE `t3`".to_owned(),
    ];
    let mut context = SplitContext::default();
    splitBatchCreateTable(&mut context, "test", &tables, &queries, &[]).unwrap();
    assert_eq!(context.completed, tables);
    assert_eq!(
        mergeQuerys(&queries),
        "CREATE TABLE `t1`;CREATE TABLE `t2`;CREATE TABLE `t3`;"
    );
    assert_eq!(context.query, Some("CREATE TABLE `t3`;".into()));
}

#[test]
fn restored_sql_rendering_and_database_creation_match_go_contract() {
    let mut context = SplitContext {
        query: Some("original query".into()),
        ..Default::default()
    };

    assert_eq!(
        showRestoredCreateDatabase(&mut context, &"db".into(), "/*from(br)*/").unwrap(),
        "/*from(br)*/CREATE DATABASE `db`"
    );
    assert_eq!(
        showRestoredCreateTable(&mut context, "D", &"t".into(), "").unwrap(),
        "CREATE TABLE `t`"
    );

    BRIECreateDatabase(&mut context, &"db".into(), "/*from(br)*/").unwrap();
    assert_eq!(context.query.as_deref(), Some("original query"));
    assert_eq!(context.created_databases, ["db:default-charset"]);
}

#[test]
fn single_table_creation_restores_session_state_on_ddl_error() {
    let mut context = SplitContext {
        query: Some("original query".into()),
        foreign_keys: true,
        create_table_error: Some("ddl failed".into()),
        ..Default::default()
    };

    let error = BRIECreateTable(&mut context, "db", &"t".into(), "/*br*/", &[]).unwrap_err();
    assert_eq!(error, "ddl failed");
    assert_eq!(context.query.as_deref(), Some("original query"));
    assert!(context.foreign_keys);
}

#[test]
fn table_render_error_does_not_mutate_session_state() {
    let mut context = SplitContext {
        query: Some("original query".into()),
        foreign_keys: true,
        render_table_error: Some("render failed".into()),
        ..Default::default()
    };

    let error = BRIECreateTable(&mut context, "db", &"t".into(), "", &[]).unwrap_err();
    assert_eq!(error, "render failed");
    assert_eq!(context.query.as_deref(), Some("original query"));
    assert!(context.foreign_keys);
}

#[test]
fn batch_creation_matches_each_split_with_its_query_and_restores_state() {
    let mut tables = BTreeMap::new();
    tables.insert("db1".into(), vec!["t1".into(), "t2".into()]);
    tables.insert("db2".into(), vec!["t3".into()]);
    let mut context = SplitContext {
        query: Some("original query".into()),
        foreign_keys: true,
        ..Default::default()
    };

    BRIECreateTables(&mut context, &tables, "/*from(br)*/", &[]).unwrap();

    assert_eq!(context.query.as_deref(), Some("original query"));
    assert!(context.foreign_keys);
    assert_eq!(context.completed, ["t1", "t2", "t3"]);
    assert_eq!(
        context.batch_queries,
        [
            (
                "db1".into(),
                vec!["t1".into(), "t2".into()],
                "/*from(br)*/CREATE TABLE `t1`;/*from(br)*/CREATE TABLE `t2`;".into(),
            ),
            (
                "db1".into(),
                vec!["t1".into()],
                "/*from(br)*/CREATE TABLE `t1`;".into(),
            ),
            (
                "db1".into(),
                vec!["t2".into()],
                "/*from(br)*/CREATE TABLE `t2`;".into(),
            ),
            (
                "db2".into(),
                vec!["t3".into()],
                "/*from(br)*/CREATE TABLE `t3`;".into(),
            ),
        ]
    );
}

#[test]
fn split_propagates_singleton_size_and_non_size_errors_without_retry() {
    let tables = vec!["t1".to_owned()];
    let queries = vec!["CREATE TABLE `t1`".to_owned()];
    let mut singleton = SplitContext {
        max_batch_size: 0,
        ..Default::default()
    };
    assert_eq!(
        splitBatchCreateTable(&mut singleton, "db", &tables, &queries, &[]),
        Err("entry too large".into())
    );
    assert_eq!(singleton.batch_queries.len(), 1);
    assert_eq!(singleton.query.as_deref(), Some("CREATE TABLE `t1`;"));

    let mut ordinary_error = SplitContext {
        batch_error: Some("permission denied".into()),
        ..Default::default()
    };
    let two_tables = vec!["t1".to_owned(), "t2".to_owned()];
    let two_queries = vec!["q1".to_owned(), "q2".to_owned()];
    assert_eq!(
        splitBatchCreateTable(&mut ordinary_error, "db", &two_tables, &two_queries, &[],),
        Err("permission denied".into())
    );
    assert_eq!(ordinary_error.batch_queries.len(), 1);
}

#[test]
fn test_show_restored_create_table_commit_39a43d9() {
    let mut context = SplitContext::default();
    assert_eq!(
        showRestoredCreateTable(&mut context, "OtherDB", &"t".into(), "/* BR */ ").unwrap(),
        "/* BR */ CREATE TABLE `t`",
    );
    BRIECreateTable(&mut context, "one", &"t".into(), "", &[]).unwrap();
    BRIECreateTables(
        &mut context,
        &BTreeMap::from([
            ("A".into(), vec!["t".into()]),
            ("B".into(), vec!["u".into()]),
        ]),
        "",
        &[],
    )
    .unwrap();
    assert_eq!(context.rendered_databases, ["OtherDB", "one", "A", "B"]);
}

#[test]
fn trusted_restore_authorizes_only_the_active_database() {
    let mut context = SplitContext {
        restore_schema: Some("previous".into()),
        ..Default::default()
    };
    let tables = BTreeMap::from([
        ("A".into(), vec!["t".into()]),
        ("B".into(), vec!["s".into()]),
    ]);
    BRIECreateTables(&mut context, &tables, "", &[]).unwrap();
    assert_eq!(context.observed, [Some("a".into()), Some("b".into())]);
    assert_eq!(context.restore_schema.as_deref(), Some("previous"));
    context.create_table_error = Some("failed".into());
    assert!(BRIECreateTable(&mut context, "db", &"t".into(), "", &[]).is_err());
    assert_eq!(context.restore_schema.as_deref(), Some("previous"));
    assert_eq!(context.observed.last().unwrap().as_deref(), Some("db"));
}

fn restore_sequence(name: &str, cycle: bool) -> tableInfo {
    tableInfo {
        name: name.into(),
        sequence: Some(SequenceInfo {
            start: 1,
            min_value: 1,
            max_value: 1000,
            increment: 1,
            cycle,
        }),
        ..Default::default()
    }
}

#[test]
fn test_brie_glue_session_read_only_sequence() {
    let ctx = taskContext::default();
    for cycle in [false, true] {
        let runtime = Arc::new(MockRuntime::default());
        let glue = new_brie_glue_for_test(runtime.clone());
        let session = glue.CreateSession(0).unwrap();
        let worker = session.GetSessionCtx();
        assert_ne!(worker, glue.sessionID);
        for db in ["restore_ro", "other_ro"] {
            session
                .CreateDatabaseOnExistError(
                    &ctx,
                    &databaseInfo {
                        name: db.into(),
                        read_only: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            session
                .CreateTable(&ctx, db, &restore_sequence("s", cycle), &[])
                .unwrap();
        }

        let execute = |sql| session.Execute(&ctx, sql);
        runtime.restore.lock().unwrap().bypass = Some((worker, "restore_ro".into()));
        // The parent session has no explicit replica-writer grant, even during restore.
        assert!(
            runtime
                .restore
                .lock()
                .unwrap()
                .sequence_sql(glue.sessionID, "select nextval(restore_ro.s)")
                .unwrap_err()
                .to_string()
                .contains("read only mode")
        );
        if cycle {
            execute("do setval(restore_ro.s, 1000)").unwrap();
            execute("do nextval(restore_ro.s)").unwrap();
        }
        execute("do setval(restore_ro.s, 41)").unwrap();
        for sql in ["do setval(other_ro.s, 99)", "do nextval(other_ro.s)"] {
            assert!(
                execute(sql)
                    .unwrap_err()
                    .to_string()
                    .contains("read only mode")
            );
        }
        execute("do setval(restore_ro.s, 41)").unwrap();
        runtime.restore.lock().unwrap().bypass = None;

        for db in ["restore_ro", "other_ro"] {
            assert!(
                session
                    .Execute(&ctx, &format!("do setval({db}.s, 99)"))
                    .unwrap_err()
                    .to_string()
                    .contains("read only mode")
            );
            let mut state = runtime.restore.lock().unwrap();
            for sql in [
                format!("select nextval({db}.s)"),
                format!("select setval({db}.s, 99)"),
            ] {
                assert!(
                    state
                        .sequence_sql(glue.sessionID, &sql)
                        .unwrap_err()
                        .to_string()
                        .contains("read only mode")
                );
            }
        }
        {
            let mut state = runtime.restore.lock().unwrap();
            let read_only = state.databases["restore_ro"];
            assert!(read_only);
            let ddl = ConstructResultOfShowCreateDatabase(&CreateDatabaseInput {
                name: "restore_ro".into(),
                read_only,
                if_not_exists: false,
                charset: "utf8mb4".into(),
                collation: "utf8mb4_bin".into(),
                placement_policy: None,
            })
            .unwrap();
            assert!(ddl.contains("READ ONLY = 1"));
            state.databases.insert("restore_ro".into(), false);
            assert!(
                state
                    .sequence_sql(glue.sessionID, "select nextval(restore_ro.s)")
                    .unwrap()
                    > 41
            );
        }
        session.Close();
    }
}

#[test]
fn test_brie_glue_session_autocommit() {
    let ctx = taskContext::default();
    for batch in [false, true] {
        for read_only in [false, true] {
            let runtime = Arc::new(MockRuntime::default());
            runtime.restore.lock().unwrap().global_autocommit = false;
            let session = new_brie_glue_for_test(runtime.clone())
                .CreateSession(0)
                .unwrap();
            session.Execute(&ctx, "set @@sql_mode = ''").unwrap();
            let db = "restore_autocommit";
            session
                .CreateDatabaseOnExistError(
                    &ctx,
                    &databaseInfo {
                        name: db.into(),
                        read_only,
                        ..Default::default()
                    },
                )
                .unwrap();
            for name in ["s1", "s2"] {
                let table = restore_sequence(name, false);
                if batch {
                    session
                        .CreateTables(&ctx, &BTreeMap::from([(db.into(), vec![table])]), &[])
                        .unwrap();
                } else {
                    session.CreateTable(&ctx, db, &table, &[]).unwrap();
                }
                runtime.restore.lock().unwrap().bypass = Some((session.GetSessionCtx(), db.into()));
                session
                    .Execute(&ctx, &format!("do setval({db}.{name}, 41)"))
                    .unwrap();
                runtime.restore.lock().unwrap().bypass = None;
            }
            let state = runtime.restore.lock().unwrap();
            assert_eq!(state.batches, if batch { 2 } else { 0 });
            assert!(!state.global_autocommit);
            assert_eq!(state.autocommit, Some(true));
            assert!(!state.in_txn);
            drop(state);
            session.Close();
        }
    }
}

#[test]
fn test_brie_glue_session_autocommit_failure_closes_worker() {
    let runtime = Arc::new(MockRuntime::default());
    runtime.restore.lock().unwrap().fail_setup = true;
    let glue = new_brie_glue_for_test(runtime.clone());
    let error = glue.CreateSession(0).err().expect("setup must fail");
    assert_eq!(error.to_string(), "autocommit setup failed");
    assert_eq!(runtime.restore.lock().unwrap().closed, vec![3]);
}
