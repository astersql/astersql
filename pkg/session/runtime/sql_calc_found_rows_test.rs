// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::runtime::{ConcreteSession, CreateAnalyzeSession};

fn query(session: &ConcreteSession, sql: &str) -> Vec<String> {
    let mut result = session
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .remove(0);
    let mut rows = vec![];
    while let Some(row) = result.Next().unwrap() {
        rows.push(row.join(" "));
    }
    result.Close().unwrap();
    rows
}

#[test]
fn sql_calc_found_rows_counts_the_unlimited_query() {
    let (_domain, session) = CreateAnalyzeSession().unwrap();
    for sql in [
        "use test",
        "create table found_rows (id int primary key, category int)",
        "insert into found_rows values (1,1),(2,1),(3,2)",
        "create table found_meta (id int, value int)",
        "insert into found_meta values (1,1),(1,2),(2,1)",
    ] {
        session.execute(sql).unwrap();
    }
    for (sql, expected, total) in [
        (
            "select SQL_CALC_FOUND_ROWS * from found_rows order by id limit 1",
            &["1 1"][..],
            "3",
        ),
        (
            "select SQL_CALC_FOUND_ROWS * from found_rows order by field(id,3,1,2) limit 1",
            &["3 2"][..],
            "3",
        ),
        (
            "select SQL_CALC_FOUND_ROWS id from found_rows order by id limit 0",
            &[][..],
            "3",
        ),
        (
            "select SQL_CALC_FOUND_ROWS id from found_rows order by id limit 20, 1",
            &[][..],
            "3",
        ),
        (
            "select SQL_CALC_FOUND_ROWS id from found_rows where id > 10 limit 1",
            &[][..],
            "0",
        ),
        (
            "select SQL_CALC_FOUND_ROWS id from found_rows where id > 1 order by id",
            &["2", "3"][..],
            "2",
        ),
        (
            "select SQL_CALC_FOUND_ROWS distinct category from found_rows order by category limit 1",
            &["1"][..],
            "2",
        ),
        (
            "select SQL_CALC_FOUND_ROWS category, count(*) as n from found_rows group by category having n >= 2 order by n limit 1",
            &["1 2"][..],
            "1",
        ),
        (
            "select SQL_CALC_FOUND_ROWS count(*) from found_rows limit 1",
            &["3"][..],
            "1",
        ),
        (
            "select SQL_CALC_FOUND_ROWS id,(select sum(t.id)) from found_rows t group by id order by id limit 1",
            &["1 1"][..],
            "3",
        ),
        (
            "select SQL_CALC_FOUND_ROWS id from (select id from found_rows order by id limit 2) s order by id limit 1",
            &["1"][..],
            "2",
        ),
        (
            "select SQL_CALC_FOUND_ROWS id from (select id from found_rows where id=1 union all select id from found_rows where id>1) s order by id limit 1",
            &["1"][..],
            "3",
        ),
        (
            "select SQL_CALC_FOUND_ROWS id from found_rows where exists (select 1 from found_meta m where m.id=found_rows.id) order by id limit 1",
            &["1"][..],
            "2",
        ),
        (
            "select SQL_CALC_FOUND_ROWS id from found_rows where id in (select id from found_meta) order by id limit 1",
            &["1"][..],
            "2",
        ),
        (
            "select SQL_CALC_FOUND_ROWS t.id from found_rows t join found_meta m on t.id=m.id order by t.id limit 1",
            &["1"][..],
            "3",
        ),
        (
            "select SQL_CALC_FOUND_ROWS distinct t.id from found_rows t join found_meta m on t.id=m.id order by t.id limit 1",
            &["1"][..],
            "2",
        ),
        (
            "select SQL_CALC_FOUND_ROWS t.id, count(*) as n from found_rows t join found_meta m on t.id=m.id group by t.id having n>1 order by n limit 1",
            &["1 2"][..],
            "1",
        ),
        ("select SQL_CALC_FOUND_ROWS 1 limit 0", &[][..], "1"),
    ] {
        assert_eq!(query(&session, sql), expected, "{sql}");
        assert_eq!(query(&session, "select found_rows()"), [total], "{sql}");
    }
    assert_eq!(
        query(
            &session,
            "select SQL_CALC_FOUND_ROWS id from found_rows order by rand() limit 1"
        )
        .len(),
        1
    );
    query(&session, "show warnings");
    assert_eq!(query(&session, "select found_rows()"), ["3"]);
    session.execute("prepare p from 'select SQL_CALC_FOUND_ROWS id from found_rows where category=? order by id limit ? offset ?'").unwrap();
    for (category, total) in [(1, "2"), (2, "1"), (1, "2")] {
        session
            .execute(&format!("set @c={category}, @n=1, @o=0"))
            .unwrap();
        assert_eq!(query(&session, "execute p using @c,@n,@o").len(), 1);
        assert_eq!(query(&session, "select found_rows()"), [total]);
    }
}

#[test]
fn sql_calc_found_rows_only_publishes_on_successful_eof() {
    let (_domain, session) = CreateAnalyzeSession().unwrap();
    assert_eq!(query(&session, "select 1 union all select 2"), ["1", "2"]);
    let mut page = session
        .execute("select SQL_CALC_FOUND_ROWS 1 limit 1")
        .unwrap()
        .remove(0);
    assert!(page.Next().unwrap().is_some());
    page.Close().unwrap();
    assert!(
        session
            .execute("select SQL_CALC_FOUND_ROWS uuid()")
            .is_err()
    );
    assert_eq!(query(&session, "select found_rows()"), ["2"]);
    assert_eq!(
        query(
            &session,
            "with c as (select 1 a union all select 2) select SQL_CALC_FOUND_ROWS a from c order by a limit 1"
        ),
        ["1"]
    );
    assert_eq!(query(&session, "select found_rows()"), ["2"]);
    assert_eq!(query(&session, "select found_rows()"), ["1"]);
}

#[test]
fn sql_calc_found_rows_cte_cache_recounts_changed_data() {
    let (_domain, session) = CreateAnalyzeSession().unwrap();
    for sql in [
        "use test",
        "create table real_cte_found_rows(id int primary key,x int)",
        "insert into real_cte_found_rows values(1,1),(2,1),(3,2),(4,2)",
        "set tidb_enable_prepared_plan_cache=ON",
        "set tidb_enable_plan_cache_for_subquery=ON",
        "prepare cte_st from 'with c as (select id from real_cte_found_rows where id>=?) select SQL_CALC_FOUND_ROWS a.id,b.id from c a join c b on a.id<b.id order by a.id,b.id limit 1'",
        "set @cut=2",
    ] {
        session.execute(sql).unwrap();
    }
    assert!(query(&session,"with c as (select id from real_cte_found_rows order by id limit 3) select SQL_CALC_FOUND_ROWS a.id,b.id from c a join c b on a.id<b.id order by a.id,b.id limit 20,1").is_empty());
    assert_eq!(query(&session, "select found_rows()"), ["3"]);
    for _ in 0..2 {
        assert_eq!(query(&session, "execute cte_st using @cut"), ["2 3"]);
        assert_eq!(query(&session, "select found_rows()"), ["3"]);
    }
    session
        .execute("insert into real_cte_found_rows values(5,3)")
        .unwrap();
    assert_eq!(query(&session, "execute cte_st using @cut"), ["2 3"]);
    assert_eq!(
        query(&session, "select found_rows(),@@last_plan_from_cache"),
        ["6 1"]
    );
}
