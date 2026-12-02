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

use astersql_kv::{Context, Storage, Transaction};
use astersql_meta::TransactionMutator;
use astersql_meta_model::ast::NewCIStr;
use astersql_meta_model::group_2::{
    GetFinishedModifyIndexArgs, IndexArg, JobArgsCompat, ModifyIndexArgs,
};
use astersql_meta_model::group_3::{ACTION_ADD_INDEX, Job, JobState, JobVersion};
use astersql_meta_model::{DBInfo, IndexInfo, SchemaState, TableInfo};
use astersql_store_mockstore_mockstorage::{KVStore, NewMockStorage};

use crate::{job_worker::JobExecutionContext, persistent_actions};

struct MetadataContext<'a>(&'a mut dyn Transaction);

impl JobExecutionContext for MetadataContext<'_> {
    fn query(&mut self, _: &str, label: &str) -> Result<Vec<Vec<String>>, String> {
        panic!("unexpected SQL during ADD INDEX cancellation: {label}");
    }

    fn with_transaction(
        &mut self,
        operation: &mut dyn FnMut(&mut dyn Transaction) -> Result<Vec<u8>, String>,
    ) -> Result<Vec<u8>, String> {
        operation(self.0)
    }
}

#[test]
fn TestCancelQueuedAddIndexKeepsExistingIndex() {
    for version in [JobVersion::V1, JobVersion::V2] {
        for (started, prepared) in [(false, true), (false, false), (true, true)] {
            let store = NewMockStorage(KVStore::NewMemory(), None).unwrap();
            let mut txn = Storage::Begin(store.as_ref(), &[]).unwrap();
            let initial_state = if started {
                SchemaState::WriteOnly
            } else {
                SchemaState::None
            };
            let index = IndexInfo {
                ID: 3,
                Name: NewCIStr("idx"),
                State: if started {
                    SchemaState::WriteOnly
                } else {
                    SchemaState::Public
                },
                ..Default::default()
            };
            let mut meta = TransactionMutator::new(txn.as_mut());
            meta.create_database(&DBInfo {
                ID: 1,
                Name: NewCIStr("test"),
                State: SchemaState::Public,
                ..Default::default()
            })
            .unwrap();
            meta.create_table(
                1,
                &TableInfo {
                    ID: 2,
                    Name: NewCIStr("t"),
                    State: SchemaState::Public,
                    Indices: vec![index.clone()],
                    ..Default::default()
                },
            )
            .unwrap();

            let mut job = Job {
                id: 10,
                tp: ACTION_ADD_INDEX,
                schema_id: 1,
                table_id: 2,
                state: JobState::Cancelling,
                schema_state: initial_state,
                version,
                ..Default::default()
            };
            if prepared {
                // For a queued job this is only a prediction, even if the ID matches.
                // The adapter persists the actual allocated index after its first step.
                job.raw_args = serde_json::to_vec(&serde_json::json!({
                    "prepared_index": index,
                }))
                .unwrap();
            } else {
                job.FillArgs(ModifyIndexArgs {
                    IndexArgs: vec![IndexArg {
                        IndexName: astersql_meta_model::group_2::ast::NewCIStr(&index.Name.O),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            }
            let mut job = Job::decode(&job.encode(!prepared).unwrap()).unwrap();
            let original_args = job.raw_args.clone();
            let result = persistent_actions::step(&mut MetadataContext(txn.as_mut()), &mut job);
            let updated = TransactionMutator::new(txn.as_mut())
                .get_table(1, 2)
                .unwrap()
                .unwrap();
            assert_eq!(updated.Indices.len(), 1, "{version:?}, started={started}");
            assert_eq!(updated.Indices[0].ID, index.ID);
            assert_eq!(updated.Indices[0].Name, index.Name);
            if started {
                assert_eq!(result, Ok(1));
                assert_eq!(job.error.as_deref(), Some("[ddl:8214]Cancelled DDL job"));
                assert_eq!(updated.Indices[0].State, SchemaState::DeleteOnly);
                assert_eq!(job.state, JobState::Rollingback);
                assert_eq!(job.schema_state, SchemaState::DeleteOnly);

                // A reloaded owner can finish rolling back this index and
                // recover its actual ID for delete-range registration.
                let mut reloaded = Job::decode(&job.encode(false).unwrap()).unwrap();
                let version =
                    persistent_actions::step(&mut MetadataContext(txn.as_mut()), &mut reloaded)
                        .unwrap();
                assert_eq!(version, 2);
                assert_eq!(reloaded.state, JobState::RollbackDone);
                assert!(
                    TransactionMutator::new(txn.as_mut())
                        .get_table(1, 2)
                        .unwrap()
                        .unwrap()
                        .Indices
                        .is_empty()
                );
                let mut reloaded = Job::decode(&reloaded.encode(false).unwrap()).unwrap();
                let args = GetFinishedModifyIndexArgs(&mut reloaded).unwrap();
                assert_eq!(args.IndexArgs.len(), 1);
                assert_eq!(args.IndexArgs[0].IndexID, index.ID);
            } else {
                assert_eq!(result, Err("[ddl:8214]Cancelled DDL job".into()));
                assert_eq!(updated.Indices[0].State, SchemaState::Public);
                assert_eq!(job.state, JobState::Cancelled);
                assert_eq!(job.schema_state, SchemaState::None);
                assert_eq!(job.raw_args, original_args);
                assert!(matches!(
                    txn.Get(
                        &Context::default(),
                        astersql_meta::transaction_meta_string_key(b"SchemaVersionKey"),
                        &[],
                    ),
                    Err(error) if astersql_kv::IsErrNotFound(&error)
                ));
            }
            txn.Commit(&Context::default()).unwrap();
        }
    }
}
