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

use super::{ConcreteSession, CreateAnalyzeSession};
use astersql_sessionctx_variable::session::RowIdShardGenerator;

fn query_rows(session: &ConcreteSession, sql: &str) -> Vec<Vec<String>> {
    let mut result = session.execute(sql).unwrap();
    let mut rows = Vec::new();
    while let Some(row) = result[0].Next().unwrap() {
        rows.push(row);
    }
    rows
}

fn rows_by_shard(session: &ConcreteSession) -> Vec<Vec<i64>> {
    let mut row_ids = std::collections::BTreeSet::new();
    let mut shards = std::collections::BTreeMap::<i64, Vec<i64>>::new();
    for row in query_rows(session, "select a, _tidb_rowid from shard_t order by a") {
        let value = row[0].parse::<i64>().unwrap();
        let row_id = row[1].parse::<i64>().unwrap();
        assert!(row_ids.insert(row_id), "duplicate _tidb_rowid {row_id}");
        shards.entry(row_id >> 48).or_default().push(value);
    }
    let mut groups: Vec<_> = shards.into_values().collect();
    groups.sort();
    groups
}

#[test]
fn test_shard_row_id_allocation_step() {
    let (_domain, session) = CreateAnalyzeSession().unwrap();
    session.execute("use test").unwrap();
    session
        .execute("create table shard_t (a int) shard_row_id_bits = 15")
        .unwrap();
    session
        .execute("set @@tidb_shard_allocate_step = 3")
        .unwrap();
    // Seed only the generator. The real INSERT and transaction paths still
    // choose when to reuse or draw a shard. Seed 12345 gives distinct prefixes
    // for every group in these scenarios.
    session.state.borrow_mut().row_id_shard_generator =
        Some((0, RowIdShardGenerator::new(12345, 3)));
    session
        .execute(
            "insert into shard_t values (1), (2), (3), (4), (5), (6), (7), (8), (9), (10), (11)",
        )
        .unwrap();
    assert_eq!(
        rows_by_shard(&session),
        [vec![1, 2, 3], vec![4, 5, 6], vec![7, 8, 9], vec![10, 11]]
    );
    assert_eq!(
        query_rows(
            &session,
            "select count(*) as rows_in_batch, count(distinct (_tidb_rowid >> 48)) as shards, \
             count(distinct _tidb_rowid) = count(*) as unique_row_ids \
             from shard_t group by (a - 1) div 3 order by (a - 1) div 3",
        ),
        [
            vec!["3", "1", "1"],
            vec!["3", "1", "1"],
            vec!["3", "1", "1"],
            vec!["2", "1", "1"]
        ]
    );

    for sql in [
        "truncate table shard_t",
        "set @@tidb_shard_allocate_step = 5",
        "begin",
        "insert into shard_t values (1), (2), (3)",
        "insert into shard_t values (4), (5), (6)",
        "insert into shard_t values (7), (8), (9)",
        "insert into shard_t values (10)",
        "commit",
    ] {
        session.execute(sql).unwrap();
    }
    assert_eq!(
        rows_by_shard(&session),
        [vec![1, 2, 3, 4, 5, 6], vec![7, 8, 9, 10]]
    );
    assert_eq!(
        query_rows(
            &session,
            "select count(*) as rows_in_batch, count(distinct (_tidb_rowid >> 48)) as shards, \
             count(distinct _tidb_rowid) = count(*) as unique_row_ids \
             from shard_t group by a <= 6 order by a <= 6 desc",
        ),
        [vec!["6", "1", "1"], vec!["4", "1", "1"]]
    );

    for sql in [
        "truncate table shard_t",
        "insert into shard_t values (10)",
        "insert into shard_t values (11)",
        "insert into shard_t values (12)",
    ] {
        session.execute(sql).unwrap();
    }
    assert_eq!(rows_by_shard(&session), [vec![10], vec![11], vec![12]]);
    assert_eq!(
        query_rows(
            &session,
            "select count(*) as rows_inserted, count(distinct _tidb_rowid) = count(*) \
             as unique_row_ids from shard_t",
        ),
        [vec!["3", "1"]]
    );
    session
        .execute("set @@tidb_shard_allocate_step = default")
        .unwrap();
}
