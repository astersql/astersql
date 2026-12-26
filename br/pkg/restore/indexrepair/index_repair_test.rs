// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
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

use crate::indexrepair::*;
use astersql_br_pkg_checkpoint::{self as cp, Context, Result, Storage};
use model::{IndexInfo, SchemaState, ast::NewCIStr};
use std::sync::{Arc, Mutex};

struct State {
    original: TableInfo,
    current: TableInfo,
    interrupt: bool,
    ddl: Vec<String>,
    modes: usize,
    // (row ID, partition ID in value, optional V1 partition ID in key).
    entries: std::collections::HashMap<i64, Vec<(i64, i64, Option<i64>)>>,
}
#[derive(Clone)]
struct Domain(Arc<Mutex<State>>);
impl RepairDomain for Domain {
    fn table(&self, s: &str, t: &str) -> Result<TableInfo> {
        assert_eq!((s, t), ("test", "t"));
        Ok(self.0.lock().unwrap().current.clone())
    }
    fn table_by_id(&self, id: i64) -> Option<TableInfo> {
        assert_eq!(id, 42);
        Some(self.0.lock().unwrap().current.clone())
    }
    fn schema_name(&self, _: i64) -> Option<String> {
        Some("test".into())
    }
    fn referred_keys(&self, _: &str, _: &str) -> Vec<rec::ReferredFKInfo> {
        vec![]
    }
    fn create_session(&self) -> Result<Box<dyn RepairSession>> {
        Ok(Box::new(self.clone()))
    }
}
fn entries(index: &IndexInfo, primary: bool) -> Vec<(i64, i64, Option<i64>)> {
    [1, 2, 11, 12]
        .into_iter()
        .filter(|id| !primary || id % 10 != 2)
        .map(|id| {
            let p = if id < 10 { 100 } else { 101 };
            let key = index.GlobalIndexVersion == model::GlobalIndexVersionV1
                && (!index.Unique || id % 10 == 2);
            (id, p, key.then_some(p))
        })
        .collect()
}
impl RepairSession for Domain {
    fn execute(&mut self, _: &Context, sql: &str) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        if sql == "set @@sql_mode=''" {
            state.modes += 1;
            return Ok(());
        }
        assert_eq!(state.modes % 10, 0);
        assert!(sql.starts_with("ALTER TABLE `test`.`t` "));
        let mut idx = state
            .original
            .Indices
            .iter()
            .find(|i| {
                (i.Primary && sql.contains("ADD PRIMARY KEY"))
                    || sql.contains(&format!("`{}`", i.Name.O))
            })
            .unwrap()
            .clone();
        assert!(idx.Global);
        if sql.contains(" DROP INDEX ") {
            assert!(state.entries.remove(&idx.ID).is_some());
            state.current.Indices.retain(|i| i.ID != idx.ID);
        } else {
            if state.interrupt {
                return Err(cp::Error::new("interrupted before create"));
            }
            let expected = if idx.Primary {
                "ADD PRIMARY KEY (`a`) NONCLUSTERED".to_owned()
            } else if idx.Unique {
                "ADD UNIQUE KEY `uk`(`a`)".to_owned()
            } else {
                format!("ADD INDEX `idx`(`{}`)", idx.Columns[0].Name.O)
            };
            assert!(
                sql.ends_with(&format!("{expected} VISIBLE GLOBAL")),
                "{sql}"
            );
            assert!(!state.current.Indices.iter().any(|i| i.Name.O == idx.Name.O));
            idx.ID += 10;
            let rows = entries(&idx, state.original.Indices.iter().any(|i| i.Primary));
            state.entries.insert(idx.ID, rows);
            state.current.Indices.push(idx);
        }
        state.ddl.push(sql.into());
        Ok(())
    }
}
fn fixture(kind: &str) -> Domain {
    let primary = kind == "global_primary";
    let mut table = TableInfo {
        ID: 42,
        DBID: 1,
        Name: NewCIStr("t"),
        Partition: Some(Default::default()),
        PKIsHandle: kind == "integer_handle",
        IsCommonHandle: kind == "common_handle",
        ..Default::default()
    };
    for column in ["id", "a", "b"] {
        table.Columns.push(model::ColumnInfo {
            Name: NewCIStr(column),
            ..Default::default()
        });
    }
    let mut data = std::collections::HashMap::new();
    for (id, name, offset) in [
        (1, "local_idx", 0usize),
        (2, "idx", if primary { 2 } else { 1 }),
        (3, if primary { "PRIMARY" } else { "uk" }, 1),
    ] {
        let idx = IndexInfo {
            ID: id,
            Name: NewCIStr(name),
            Global: id != 1,
            Unique: id == 3,
            Primary: name == "PRIMARY",
            State: SchemaState::Public,
            GlobalIndexVersion: if id != 1 && kind == "hidden_handle" {
                model::GlobalIndexVersionV1
            } else {
                0
            },
            Columns: vec![model::IndexColumn {
                Name: table.Columns[offset].Name.clone(),
                Offset: offset as isize,
                Length: -1,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut rows = entries(&idx, primary);
        if idx.Global {
            for (_, value, key) in &mut rows {
                *value = 99999999;
                *key = key.map(|_| 99999999);
            }
        }
        data.insert(id, rows);
        table.Indices.push(idx);
    }
    Domain(Arc::new(Mutex::new(State {
        current: table.clone(),
        original: table,
        interrupt: true,
        ddl: vec![],
        modes: 0,
        entries: data,
    })))
}
#[test]
fn TestRepairGlobalIndexes() {
    let ctx = Context::Background();
    for kind in [
        "integer_handle",
        "common_handle",
        "hidden_handle",
        "global_primary",
    ] {
        let dom = fixture(kind);
        let mut rec = IngestRecorder::New();
        rec.AddGlobalIndexes(dom.table_by_id(42).as_ref());
        let manager = cp::NewSnapshotStorageMetaManager(
            Arc::new(cp::MemStorage::new()),
            None,
            1,
            "snapshot",
            1,
        );
        let resume = || RepairIndexes(&ctx, &dom, None, Some(manager.as_ref()), None);
        assert!(
            RepairIndexes(&ctx, &dom, Some(&mut rec), Some(manager.as_ref()), None)
                .unwrap_err()
                .to_string()
                .contains("interrupted")
        );
        assert_eq!(
            manager
                .LoadCheckpointIngestIndexRepairSQLs(&ctx)
                .unwrap()
                .SQLs
                .len(),
            2
        );
        dom.0.lock().unwrap().interrupt = false;
        resume().unwrap();
        {
            let mut state = dom.0.lock().unwrap();
            assert_eq!(state.ddl.len(), 4);
            assert_eq!(state.current.Indices.len(), 3);
            for idx in &state.current.Indices {
                let old = state
                    .original
                    .Indices
                    .iter()
                    .find(|i| i.Name.O == idx.Name.O)
                    .unwrap();
                if idx.Global {
                    assert!(idx.ID > old.ID);
                } else {
                    assert_eq!(idx.ID, old.ID);
                }
                assert_eq!(
                    state.entries[&idx.ID],
                    entries(idx, kind == "global_primary")
                );
            }
            state
                .current
                .Indices
                .iter_mut()
                .find(|i| i.Global)
                .unwrap()
                .State = SchemaState::WriteReorganization;
        }
        assert!(
            resume()
                .unwrap_err()
                .to_string()
                .contains("is still being rebuilt")
        );
        dom.0
            .lock()
            .unwrap()
            .current
            .Indices
            .iter_mut()
            .find(|i| i.Global)
            .unwrap()
            .State = SchemaState::Public;
        resume().unwrap();
        assert_eq!(dom.0.lock().unwrap().ddl.len(), 4);
    }
}

#[test]
fn export_preserves_index_attributes() {
    let dom = fixture("integer_handle");
    {
        let mut state = dom.0.lock().unwrap();
        let idx = &mut state.current.Indices[1];
        idx.Columns[0].Length = 4;
        idx.Invisible = true;
        idx.ConditionExprString = "a IS NOT NULL".into();
        idx.Comment = "comment".into();
        idx.Tp = model::ast::IndexType::Hash;
    }
    let mut rec = IngestRecorder::New();
    rec.AddGlobalIndexes(dom.table_by_id(42).as_ref());
    let ctx = Context::Background();
    let output = cp::MemStorage::new();
    RepairIndexes(&ctx, &dom, Some(&mut rec), None, Some(&output)).unwrap();
    let sql = String::from_utf8(output.ReadFile(&ctx, "add-index.sql").unwrap()).unwrap();
    assert!(sql.contains(
        "ADD INDEX `idx`(`a`(4)) WHERE a IS NOT NULL USING HASH COMMENT 'comment' INVISIBLE GLOBAL;"
    ));
    assert_eq!(sql.matches("ALTER TABLE").count(), 2);
    assert_eq!(dom.0.lock().unwrap().ddl.len(), 2);
}
