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

// `fetchShowAffinity` 单元测试：验证亲和组状态映射为展示行。

use std::collections::HashMap;

use crate::show_affinity::{
    AffinityLevel, AffinityPartition, AffinityPrivilegeChecker, AffinitySchemaTables,
    AffinityState, AffinityTable, ShowAffinityRuntime, ShowAffinityValue, fetchShowAffinity,
};
use astersql_parser_mysql::privs::{AllPrivMask, PrivilegeType, SelectPriv};
use astersql_privilege::RoleIdentity;

/// 测试用运行时：可组合过滤器、库表清单与 PD 状态。
struct AffinityRuntime {
    field_filter: Option<String>,
    pattern_result: bool,
    prefix: Option<String>,
    checker: Option<Grants>,
    roles: Vec<RoleIdentity>,
    schema: astersql_infoschema::infoschemaV2,
    states: Result<HashMap<String, AffinityState>, &'static str>,
    requested_group_ids: Vec<Vec<String>>,
    rows: Vec<Vec<ShowAffinityValue>>,
}

fn snapshot(schemas: Vec<AffinitySchemaTables>) -> astersql_infoschema::infoschemaV2 {
    use astersql_infoschema::{CiString, DBInfo, NewInfoSchemaV2, NewV2Data, Table};
    use astersql_meta_model::{
        PartitionDefinition, PartitionInfo, TableAffinityInfo, TableInfo, ast::NewCIStr,
    };
    let data = NewV2Data();
    for (i, schema) in schemas.into_iter().enumerate() {
        let db = DBInfo {
            id: i as i64 + 1,
            name: CiString::new(schema.database_name),
            ..Default::default()
        };
        data.addDB(1, db.clone());
        for table in schema.tables {
            let info = TableInfo {
                ID: table.id,
                DBID: db.id,
                Name: NewCIStr(&table.name),
                Affinity: table.level.map(|level| TableAffinityInfo {
                    Level: match level {
                        AffinityLevel::Table => "table",
                        AffinityLevel::Partition => "partition",
                        AffinityLevel::Other => "other",
                    }
                    .into(),
                }),
                Partition: (!table.partitions.is_empty()).then(|| PartitionInfo {
                    Enable: true,
                    Num: table.partitions.len() as _,
                    Definitions: table
                        .partitions
                        .into_iter()
                        .map(|p| PartitionDefinition {
                            ID: p.id,
                            Name: NewCIStr(&p.name),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            data.add(&db, Table::from_model(info), 1);
        }
    }
    NewInfoSchemaV2(data, 1, 1)
}

impl Default for AffinityRuntime {
    fn default() -> Self {
        Self {
            field_filter: None,
            pattern_result: true,
            prefix: None,
            checker: None,
            roles: Vec::new(),
            schema: snapshot(vec![AffinitySchemaTables {
                database_name: "test".into(),
                tables: vec![AffinityTable {
                    id: 11,
                    name: "T".into(),
                    lowercase_name: "t".into(),
                    level: Some(AffinityLevel::Table),
                    partitions: Vec::new(),
                }],
            }]),
            states: Ok(HashMap::from([(
                "table-11".into(),
                AffinityState {
                    leader_store_id: 1,
                    voter_store_ids: vec![2, 3],
                    phase: "stable".into(),
                    region_count: 8,
                    affinity_region_count: 7,
                },
            )])),
            requested_group_ids: Vec::new(),
            rows: Vec::new(),
        }
    }
}

impl ShowAffinityRuntime for AffinityRuntime {
    type Context = ();
    type Error = &'static str;

    type Checker = Grants;

    fn privilege_checker(&self) -> Option<&Grants> {
        self.checker.as_ref()
    }
    fn active_roles(&self) -> &[RoleIdentity] {
        &self.roles
    }
    fn field_filter(&self) -> Option<String> {
        self.field_filter.clone()
    }
    fn field_pattern_matches(&self, name: &str) -> bool {
        self.pattern_result
            && self
                .prefix
                .as_deref()
                .is_none_or(|prefix| name.starts_with(prefix))
    }
    fn statement_schema(&self) -> &dyn astersql_infoschema::InfoSchema {
        &self.schema
    }
    fn table_group_id(&self, table_id: i64) -> String {
        format!("table-{table_id}")
    }
    fn partition_group_id(&self, table_id: i64, partition_id: i64) -> String {
        format!("partition-{table_id}-{partition_id}")
    }
    fn group_states(
        &mut self,
        _: &mut (),
        group_ids: &[String],
    ) -> Result<HashMap<String, AffinityState>, &'static str> {
        self.requested_group_ids.push(group_ids.to_vec());
        self.states.clone()
    }
    fn append_row(&mut self, row: Vec<ShowAffinityValue>) {
        self.rows.push(row);
    }
}

/// Go 在精确过滤命中后仍会应用同时存在的 LIKE 模式。
#[test]
fn exact_filter_does_not_bypass_like_pattern() {
    let mut runtime = AffinityRuntime {
        field_filter: Some("t".into()),
        pattern_result: false,
        ..AffinityRuntime::default()
    };

    fetchShowAffinity(&mut runtime, &mut ()).unwrap();

    assert!(runtime.rows.is_empty());
    assert!(runtime.requested_group_ids.is_empty());
}

/// 分区级亲和按每个分区展开；无状态的组保持原生 NULL。
#[test]
fn partition_affinity_and_missing_state_match_go_rows() {
    let mut runtime = AffinityRuntime {
        field_filter: Some("parts".into()),
        schema: snapshot(vec![AffinitySchemaTables {
            database_name: "db2".into(),
            tables: vec![
                AffinityTable {
                    id: 10,
                    name: "plain".into(),
                    lowercase_name: "plain".into(),
                    level: None,
                    partitions: Vec::new(),
                },
                AffinityTable {
                    id: 20,
                    name: "Parts".into(),
                    lowercase_name: "parts".into(),
                    level: Some(AffinityLevel::Partition),
                    partitions: vec![
                        AffinityPartition {
                            id: 21,
                            name: "p0".into(),
                        },
                        AffinityPartition {
                            id: 22,
                            name: "p1".into(),
                        },
                    ],
                },
                AffinityTable {
                    id: 30,
                    name: "Other".into(),
                    lowercase_name: "other".into(),
                    level: Some(AffinityLevel::Other),
                    partitions: Vec::new(),
                },
            ],
        }]),
        states: Ok(HashMap::from([(
            "partition-20-21".into(),
            AffinityState {
                leader_store_id: 0,
                voter_store_ids: Vec::new(),
                phase: "pending".into(),
                region_count: 3,
                affinity_region_count: 1,
            },
        )])),
        ..AffinityRuntime::default()
    };

    fetchShowAffinity(&mut runtime, &mut ()).unwrap();

    assert_eq!(
        runtime.rows,
        vec![
            vec![
                ShowAffinityValue::String("db2".into()),
                ShowAffinityValue::String("Parts".into()),
                ShowAffinityValue::String("p0".into()),
                ShowAffinityValue::Null,
                ShowAffinityValue::Null,
                ShowAffinityValue::String("Pending".into()),
                ShowAffinityValue::U64(3),
                ShowAffinityValue::U64(1),
            ],
            vec![
                ShowAffinityValue::String("db2".into()),
                ShowAffinityValue::String("Parts".into()),
                ShowAffinityValue::String("p1".into()),
                ShowAffinityValue::Null,
                ShowAffinityValue::Null,
                ShowAffinityValue::Null,
                ShowAffinityValue::Null,
                ShowAffinityValue::Null,
            ],
        ]
    );
    assert_eq!(
        runtime.requested_group_ids,
        vec![vec![
            "partition-20-21".to_owned(),
            "partition-20-22".to_owned(),
        ]]
    );
}

/// 阶段映射保留 Go 的三个已知文案和未知值透传分支。
#[test]
fn preparing_and_unknown_phases_match_go_status_mapping() {
    let table = |id, name: &str| AffinityTable {
        id,
        name: name.into(),
        lowercase_name: name.into(),
        level: Some(AffinityLevel::Table),
        partitions: Vec::new(),
    };
    let state = |phase: &str| AffinityState {
        leader_store_id: 0,
        voter_store_ids: Vec::new(),
        phase: phase.into(),
        region_count: 0,
        affinity_region_count: 0,
    };
    let mut runtime = AffinityRuntime {
        schema: snapshot(vec![AffinitySchemaTables {
            database_name: "test".into(),
            tables: vec![table(1, "a"), table(2, "b")],
        }]),
        states: Ok(HashMap::from([
            ("table-1".into(), state("preparing")),
            ("table-2".into(), state("custom")),
        ])),
        ..AffinityRuntime::default()
    };

    fetchShowAffinity(&mut runtime, &mut ()).unwrap();

    assert_eq!(
        runtime.rows[1][5],
        ShowAffinityValue::String("Preparing".into())
    );
    assert_eq!(
        runtime.rows[0][5],
        ShowAffinityValue::String("custom".into())
    );
}

/// PD 查询错误必须原样向上传播，且不能输出半成品行。
#[test]
fn group_state_error_is_propagated_without_rows() {
    let mut runtime = AffinityRuntime {
        states: Err("pd unavailable"),
        ..AffinityRuntime::default()
    };

    assert_eq!(
        fetchShowAffinity(&mut runtime, &mut ()),
        Err("pd unavailable")
    );
    assert!(runtime.rows.is_empty());
    assert_eq!(
        runtime.requested_group_ids,
        vec![vec!["table-11".to_owned()]]
    );
}

/// 核对 leader / voters / Stable 阶段与 Region 计数是否正确写入结果行。
#[test]
fn show_affinity_maps_group_state_to_visible_row() {
    let mut runtime = AffinityRuntime::default();
    fetchShowAffinity(&mut runtime, &mut ()).unwrap();
    assert_eq!(
        runtime.rows,
        vec![vec![
            ShowAffinityValue::String("test".into()),
            ShowAffinityValue::String("T".into()),
            ShowAffinityValue::Null,
            ShowAffinityValue::U64(1),
            ShowAffinityValue::String("2,3".into()),
            ShowAffinityValue::String("Stable".into()),
            ShowAffinityValue::U64(8),
            ShowAffinityValue::U64(7),
        ]]
    );
    assert_eq!(
        runtime.requested_group_ids,
        vec![vec!["table-11".to_owned()]]
    );
}

#[derive(Default)]
struct Grants {
    root: bool,
    table_select: bool,
    reader_granted: bool,
}

impl AffinityPrivilegeChecker for Grants {
    fn request_verification(
        &self,
        roles: &[RoleIdentity],
        db: &str,
        table: &str,
        column: &str,
        mask: PrivilegeType,
    ) -> bool {
        assert_eq!(column, "");
        assert_eq!(mask, AllPrivMask);
        let reader = self.reader_granted
            && roles
                .iter()
                .any(|role| role.username == "affinity_reader" && role.hostname == "%");
        self.root
            || (db == "pub_db"
                && table == "part_t"
                && mask.0 & SelectPriv.0 != 0
                && (self.table_select || reader))
    }
}

#[test]
#[allow(non_snake_case)]
fn TestShowAffinityPrivilege() {
    use ShowAffinityValue::{Null, String as Text};

    let mut runtime = AffinityRuntime {
        schema: snapshot(vec![
            AffinitySchemaTables {
                database_name: "secret_db".into(),
                tables: vec![AffinityTable {
                    id: 10,
                    name: "secret_t".into(),
                    lowercase_name: "secret_t".into(),
                    level: Some(AffinityLevel::Table),
                    partitions: vec![],
                }],
            },
            AffinitySchemaTables {
                database_name: "pub_db".into(),
                tables: vec![AffinityTable {
                    id: 20,
                    name: "part_t".into(),
                    lowercase_name: "part_t".into(),
                    level: Some(AffinityLevel::Partition),
                    partitions: vec![
                        AffinityPartition {
                            id: 21,
                            name: "p0".into(),
                        },
                        AffinityPartition {
                            id: 22,
                            name: "p1".into(),
                        },
                    ],
                }],
            },
        ]),
        states: Ok(HashMap::new()),
        checker: Some(Grants {
            root: true,
            ..Grants::default()
        }),
        ..AffinityRuntime::default()
    };
    let partitions = ["p0", "p1"].map(|name| {
        vec![
            Text("pub_db".into()),
            Text("part_t".into()),
            Text(name.into()),
            Null,
            Null,
            Null,
            Null,
            Null,
        ]
    });
    fetchShowAffinity(&mut runtime, &mut ()).unwrap();
    assert_eq!(
        runtime.rows[0],
        vec![
            Text("secret_db".into()),
            Text("secret_t".into()),
            Null,
            Null,
            Null,
            Null,
            Null,
            Null
        ]
    );
    assert_eq!(&runtime.rows[1..], &partitions);
    assert_eq!(
        runtime.requested_group_ids,
        vec![vec!["table-10", "partition-20-21", "partition-20-22"]]
    );
    runtime.rows.clear();
    runtime.requested_group_ids.clear();

    let check_hidden = |runtime: &mut AffinityRuntime| {
        fetchShowAffinity(runtime, &mut ()).unwrap();
        assert!(runtime.rows.is_empty());
        assert!(runtime.requested_group_ids.is_empty());
    };
    let check_visible = |runtime: &mut AffinityRuntime| {
        for (prefix, exact) in [(None, None), (Some("part"), None), (None, Some("part_t"))] {
            runtime.prefix = prefix.map(str::to_owned);
            runtime.field_filter = exact.map(str::to_owned);
            fetchShowAffinity(runtime, &mut ()).unwrap();
            assert_eq!(runtime.rows, partitions);
            assert_eq!(
                runtime.requested_group_ids,
                vec![vec!["partition-20-21", "partition-20-22"]]
            );
            runtime.rows.clear();
            runtime.requested_group_ids.clear();
        }
        runtime.field_filter = None;
    };

    runtime.checker = Some(Grants::default());
    check_hidden(&mut runtime);
    runtime.checker.as_mut().unwrap().table_select = true;
    check_visible(&mut runtime);
    runtime.checker.as_mut().unwrap().table_select = false;
    check_hidden(&mut runtime);
    runtime.checker.as_mut().unwrap().reader_granted = true;
    check_hidden(&mut runtime);
    runtime.roles.push(RoleIdentity {
        username: "affinity_reader".into(),
        hostname: "%".into(),
    });
    check_visible(&mut runtime);
}

#[test]
#[allow(non_snake_case)]
fn TestShowAffinitySnapshot() {
    use ShowAffinityValue::{Null, String as Text};
    use astersql_infoschema::{CiString, DBInfo, NewInfoSchemaV2, Table};
    use astersql_meta_model::{TableAffinityInfo, TableInfo, ast::NewCIStr};
    let historical = snapshot(vec![AffinitySchemaTables {
        database_name: "test".into(),
        tables: vec![AffinityTable {
            id: 1,
            name: "p".into(),
            lowercase_name: "p".into(),
            level: Some(AffinityLevel::Partition),
            partitions: vec![
                AffinityPartition {
                    id: 2,
                    name: "p0".into(),
                },
                AffinityPartition {
                    id: 3,
                    name: "p1".into(),
                },
            ],
        }],
    }]);
    let data = historical.Data.clone();
    let db = DBInfo {
        id: 1,
        name: CiString::new("test"),
        ..Default::default()
    };
    data.remove(db.name.clone(), 1, CiString::new("p"), 1, 2);
    data.add(
        &db,
        Table::from_model(TableInfo {
            ID: 4,
            Name: NewCIStr("current_t"),
            Affinity: Some(TableAffinityInfo {
                Level: "table".into(),
            }),
            ..Default::default()
        }),
        3,
    );
    let mut runtime = AffinityRuntime {
        schema: NewInfoSchemaV2(data, 3, 3),
        ..Default::default()
    };
    fetchShowAffinity(&mut runtime, &mut ()).unwrap();
    assert_eq!(runtime.rows.len(), 1);
    assert_eq!(
        &runtime.rows[0][..3],
        &[Text("test".into()), Text("current_t".into()), Null]
    );
    runtime.rows.clear();
    runtime.schema = historical;
    fetchShowAffinity(&mut runtime, &mut ()).unwrap();
    assert_eq!(runtime.rows.len(), 2);
    for (row, name) in runtime.rows.iter().zip(["p0", "p1"]) {
        assert_eq!(
            &row[..3],
            &[Text("test".into()), Text("p".into()), Text(name.into())]
        );
    }
    assert_eq!(
        runtime.requested_group_ids,
        vec![vec!["table-4"], vec!["partition-1-2", "partition-1-3"]]
    );
}
