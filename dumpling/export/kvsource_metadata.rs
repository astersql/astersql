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

use std::sync::OnceLock;

use astersql_kv::{self as kv, Context, Key, ValueEntry};
use astersql_meta::{
    auto_increment_id_key, auto_random_table_id_key, auto_table_id_key, is_table_key,
};
use astersql_meta_model::{DBInfo, DecodeDBInfo, DecodeTableInfo, TableInfo, group_3::PolicyInfo};
use astersql_structure::{NewStructure, TxStructure};

use crate::dumpservice_client::{Client, Range};
use crate::{Error, Result, errors_new, tcontext};

type Pair = (Vec<u8>, Vec<u8>);

pub(super) struct MetadataSnapshot {
    client: Client,
    context: tcontext::Context,
    shards: Vec<MetadataShard>,
}

struct MetadataShard {
    range: Range,
    rows: OnceLock<Result<Vec<Pair>>>,
}

impl MetadataSnapshot {
    pub(super) fn new(context: &tcontext::Context, client: Client) -> Result<Self> {
        let ranges = client.shards(
            context,
            &Range {
                start: b"m".to_vec(),
                end: b"n".to_vec(),
            },
        )?;
        Ok(Self {
            client,
            context: context.clone(),
            shards: ranges
                .into_iter()
                .map(|range| MetadataShard {
                    range,
                    rows: OnceLock::new(),
                })
                .collect(),
        })
    }

    fn load<'a>(&self, shard: &'a MetadataShard) -> Result<&'a [Pair]> {
        if self.context.Done() {
            return Err(errors_new("context canceled"));
        }
        shard
            .rows
            .get_or_init(|| {
                let mut scan = self.client.scan(&self.context, &shard.range)?;
                let (mut key, mut value) = (Vec::new(), Vec::new());
                let mut rows = Vec::new();
                while scan.read_row(&mut key, &mut value)? {
                    if key < shard.range.start || key >= shard.range.end {
                        return Err(errors_new(format!(
                            "metadata key {} is outside shard [{}, {})",
                            hex::encode(&key),
                            hex::encode(&shard.range.start),
                            hex::encode(&shard.range.end)
                        )));
                    }
                    rows.push((key.clone(), value.clone()));
                }
                rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                if let Some(duplicate) = rows.windows(2).find(|pair| pair[0].0 == pair[1].0) {
                    return Err(errors_new(format!(
                        "duplicate metadata key {}",
                        hex::encode(&duplicate[0].0)
                    )));
                }
                Ok(rows)
            })
            .as_deref()
            .map_err(Clone::clone)
    }

    fn iterate(&self, lower: &[u8], upper: &[u8], reverse: bool) -> Result<Box<dyn kv::Iterator>> {
        let mut rows = Vec::new();
        if lower < upper {
            let first = self
                .shards
                .partition_point(|shard| shard.range.end.as_slice() <= lower);
            for shard in self.shards[first..]
                .iter()
                .take_while(|shard| shard.range.start.as_slice() < upper)
            {
                let pairs = self.load(shard)?;
                let start = pairs.partition_point(|pair| pair.0.as_slice() < lower);
                let end = pairs.partition_point(|pair| pair.0.as_slice() < upper);
                rows.extend_from_slice(&pairs[start..end]);
            }
        }
        if !reverse {
            rows.reverse();
        }
        Ok(Box::new(MetadataIterator(rows)))
    }
}

struct MetadataIterator(Vec<Pair>);

impl kv::Iterator for MetadataIterator {
    fn Valid(&self) -> bool {
        !self.0.is_empty()
    }
    fn Key(&self) -> Key {
        Key(self.0.last().map_or_else(Vec::new, |pair| pair.0.clone()))
    }
    fn Value(&self) -> Vec<u8> {
        self.0.last().map_or_else(Vec::new, |pair| pair.1.clone())
    }
    fn Next(&mut self) -> std::result::Result<(), astersql_errors::SharedError> {
        self.0
            .pop()
            .map(|_| ())
            .ok_or_else(|| astersql_errors::New("metadata iterator is invalid"))
    }
    fn Close(&mut self) {
        self.0.clear();
    }
}

impl kv::Getter for MetadataSnapshot {
    fn Get(
        &self,
        context: &Context,
        key: Key,
        options: &[kv::GetOption],
    ) -> std::result::Result<ValueEntry, astersql_errors::SharedError> {
        if !options.is_empty() {
            return Err(astersql_errors::New(
                "dump service metadata does not support Get options",
            ));
        }
        if self.context.Done() || context.is_cancelled() {
            return Err(astersql_errors::New("context canceled"));
        }
        let index = self
            .shards
            .partition_point(|shard| shard.range.end <= key.0);
        let missing = || kv::ErrNotExist.FastGenByArgs(&[]);
        let shard = self
            .shards
            .get(index)
            .filter(|shard| shard.range.start <= key.0)
            .ok_or_else(missing)?;
        let pairs = self.load(shard).map_err(shared_error)?;
        let index = pairs
            .binary_search_by(|(candidate, _)| candidate.cmp(&key.0))
            .map_err(|_| missing())?;
        Ok(kv::NewValueEntry(pairs[index].1.clone(), 0))
    }
}

impl kv::Retriever for MetadataSnapshot {
    fn Iter(
        &self,
        lower: Key,
        upper: Option<Key>,
    ) -> std::result::Result<Box<dyn kv::Iterator>, astersql_errors::SharedError> {
        self.iterate(
            &lower.0,
            upper.as_ref().map_or(b"n".as_slice(), |key| &key.0),
            false,
        )
        .map_err(shared_error)
    }
    fn IterReverse(
        &self,
        upper: Option<Key>,
        lower: Option<Key>,
    ) -> std::result::Result<Box<dyn kv::Iterator>, astersql_errors::SharedError> {
        self.iterate(
            lower.as_ref().map_or(b"m".as_slice(), |key| &key.0),
            upper.as_ref().map_or(b"n".as_slice(), |key| &key.0),
            true,
        )
        .map_err(shared_error)
    }
}

impl kv::Snapshot for MetadataSnapshot {
    fn BatchGet(
        &self,
        context: &Context,
        keys: &[Key],
        options: &[kv::BatchGetOption],
    ) -> std::result::Result<
        std::collections::HashMap<String, ValueEntry>,
        astersql_errors::SharedError,
    > {
        if !options.is_empty() {
            return Err(astersql_errors::New(
                "dump service metadata does not support BatchGet options",
            ));
        }
        let mut result = std::collections::HashMap::new();
        for key in keys {
            match <Self as kv::Getter>::Get(self, context, key.clone(), &[]) {
                Ok(value) => {
                    result.insert(kv::KeyMapName(key.as_ref()), value);
                }
                Err(error) if kv::IsErrNotFound(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(result)
    }
    fn SetOption(&mut self, _: i32, _: Option<Box<dyn std::any::Any>>) {}
}

fn shared_error(error: Error) -> astersql_errors::SharedError {
    astersql_errors::New(error.msg)
}

pub(super) struct Metadata(TxStructure);

impl Metadata {
    pub fn new(snapshot: MetadataSnapshot) -> Self {
        Self(NewStructure(Box::new(snapshot), None, b"m".to_vec()))
    }

    pub fn databases(&self) -> Result<Vec<DBInfo>> {
        self.0
            .HGetAll(b"DBs")
            .map_err(|err| errors_new(err.to_string()))?
            .into_iter()
            .map(|pair| DecodeDBInfo(&pair.Value).map_err(|err| errors_new(err.to_string())))
            .collect()
    }

    pub fn iter_tables(
        &self,
        database: &DBInfo,
        mut visit: impl FnMut(TableInfo) -> Result<()>,
    ) -> Result<()> {
        self.0
            .IterateHash(format!("DB:{}", database.ID).as_bytes(), |field, value| {
                if is_table_key(field) {
                    let table = DecodeTableInfo(value).map_err(astersql_errors::New)?;
                    visit(table).map_err(shared_error)?;
                }
                Ok(())
            })
            .map_err(|err| errors_new(err.to_string()))
    }

    pub fn policies(&self) -> Result<Vec<PolicyInfo>> {
        self.0
            .HGetAll(b"Policies")
            .map_err(|err| errors_new(err.to_string()))?
            .into_iter()
            .filter(|pair| pair.Field.starts_with(b"Policy:"))
            .map(|pair| {
                let Some((0, payload)) = pair
                    .Value
                    .split_first()
                    .map(|(magic, payload)| (*magic, payload))
                else {
                    return Err(errors_new("invalid placement policy encoding"));
                };
                serde_json::from_slice(payload).map_err(|err| errors_new(err.to_string()))
            })
            .collect()
    }

    pub fn auto_id(&self, db_id: i64, table: &TableInfo) -> Result<(Option<i64>, Option<i64>)> {
        let hash = format!("DB:{db_id}");
        let next = |field: Vec<u8>| -> Result<i64> {
            self.0
                .HGetInt64(hash.as_bytes(), &field)
                .map(|n| n.wrapping_add(1))
                .map_err(|err| errors_new(err.to_string()))
        };
        let auto_inc = table
            .GetAutoIncrementColInfo()
            .map(|_| {
                next(if table.SepAutoInc() {
                    auto_increment_id_key(table.ID)
                } else {
                    auto_table_id_key(table.ID)
                })
            })
            .transpose()?;
        let auto_rand = if table.ContainsAutoRandomBits() {
            Some(next(auto_random_table_id_key(table.ID))?)
        } else {
            None
        };
        Ok((auto_inc, auto_rand))
    }
}
