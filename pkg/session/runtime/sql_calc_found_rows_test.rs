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
        (
            "select SQL_CALC_FOUND_ROWS dayname('2026-01-01') as d, count(*) from (select dayname('2026-01-01') as d from found_rows) s where s.d is not null group by dayname('2026-01-01') with rollup order by d limit 1",
            &["<nil> 3"][..],
            "2",
        ),
        (
            "with s as (select dayname('2026-01-01') as d from found_rows) select SQL_CALC_FOUND_ROWS dayname('2026-01-01') as d, count(*) from s where s.d is not null group by dayname('2026-01-01') with rollup order by d limit 1",
            &["<nil> 3"][..],
            "2",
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

fn check_noop_warning(session: &ConcreteSession, mode: &str) {
    let warnings = query(session, "show warnings");
    if mode == "WARN" {
        assert_eq!(
            warnings,
            [
                "Warning 1235 function SQL_CALC_FOUND_ROWS has only noop implementation in tidb now, use tidb_enable_noop_functions to enable these functions"
            ]
        );
    } else {
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}

fn unsupported(session: &ConcreteSession, sql: &str) {
    let err = session
        .execute(sql)
        .err()
        .unwrap_or_else(|| panic!("accepted {sql}"));
    assert!(err.to_string().contains(":1235]"), "{sql}: {err}");
}

#[test]
fn sql_calc_found_rows_noop_fallback_shapes() {
    let (_domain, session) = CreateAnalyzeSession().unwrap();
    let exec = |sql: &str| {
        session
            .execute(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    };
    for sql in [
        "use test",
        "create table fr_t(id int primary key, g int, key(g))",
        "create table fr_u(id int primary key)",
        "create table fr_d(id int)",
        "insert into fr_t values (1,1),(2,1),(3,2),(4,2)",
        "insert into fr_u values (5),(6)",
        "set tidb_enable_non_prepared_plan_cache=ON",
        "set tidb_enable_prepared_plan_cache=ON",
    ] {
        exec(sql);
    }
    let union =
        "select SQL_CALC_FOUND_ROWS id from fr_t union all select id from fr_u order by id limit 1";
    let window = "select SQL_CALC_FOUND_ROWS id, row_number() over (order by id) rn from fr_t order by id limit 1";
    for mode in ["OFF", "ON", "WARN"] {
        exec(&format!("set tidb_enable_noop_functions={mode}"));
        assert_eq!(
            query(
                &session,
                "with c as (select 1 as id union all select 2) select SQL_CALC_FOUND_ROWS * from c order by id limit 1"
            ),
            ["1"]
        );
        assert!(query(&session, "show warnings").is_empty());
        assert_eq!(query(&session, "select found_rows()"), ["2"]);
        if mode == "OFF" {
            unsupported(&session, union);
            continue;
        }
        assert_eq!(
            query(
                &session,
                "select SQL_CALC_FOUND_ROWS id from fr_t order by id limit 1"
            ),
            ["1"]
        );
        assert!(query(&session, "show warnings").is_empty());
        assert_eq!(query(&session, "select found_rows()"), ["4"]);
        let fallback = |sql: &str, row: &str| {
            assert_eq!(query(&session, sql), [row], "{sql}");
            check_noop_warning(&session, mode);
            assert_eq!(query(&session, "select found_rows()"), ["1"]);
        };
        fallback(union, "1");
        assert!(
            query(&session, &format!("explain {union}"))
                .iter()
                .all(|line| !line.contains("CalcFoundRows"))
        );
        for _ in 0..2 {
            fallback(window, "1 1");
        }
        exec("begin");
        fallback(
            "select SQL_CALC_FOUND_ROWS id from fr_t order by id limit 1 for update",
            "1",
        );
        fallback(
            "select SQL_CALC_FOUND_ROWS id from fr_t where id=1 for update",
            "1",
        );
        exec("rollback");
        exec("delete from fr_d");
        exec("insert into fr_d select SQL_CALC_FOUND_ROWS id from fr_t order by id limit 1");
        check_noop_warning(&session, mode);
        assert_eq!(query(&session, "select id from fr_d"), ["1"]);
        exec(
            "create or replace view fr_v1 as select SQL_CALC_FOUND_ROWS id from fr_t order by id limit 2",
        );
        check_noop_warning(&session, mode);
        assert!(query(&session, "show create view fr_v1")[0].contains("SQL_CALC_FOUND_ROWS"));
        assert_eq!(query(&session, "select id from fr_v1"), ["1", "2"]);
        fallback(
            "select SQL_CALC_FOUND_ROWS id from fr_t where rand() < 2 order by id limit 1",
            "1",
        );
        fallback(
            "select SQL_CALC_FOUND_ROWS @fr_v := id from fr_t order by id limit 1",
            "1",
        );
        assert_eq!(query(&session, "select @fr_v"), ["1"]);
    }
    exec("set tidb_enable_noop_functions=ON");
    exec(&format!("prepare st_union from '{union}'"));
    exec(
        "prepare st_win from 'select SQL_CALC_FOUND_ROWS id, row_number() over (order by id) rn from fr_t where id >= ? order by id limit 1'",
    );
    exec("prepare st_lock from 'select SQL_CALC_FOUND_ROWS id from fr_t where id = ? for update'");
    exec("set @p=1");
    for mode in ["ON", "WARN", "OFF"] {
        exec(&format!("set tidb_enable_noop_functions={mode}"));
        for (sql, row) in [
            ("execute st_union", "1"),
            ("execute st_win using @p", "1 1"),
            ("execute st_lock using @p", "1"),
            ("execute st_lock using @p", "1"),
        ] {
            if mode == "OFF" {
                unsupported(&session, sql);
            } else {
                assert_eq!(query(&session, sql), [row]);
                check_noop_warning(&session, mode);
                assert_eq!(
                    query(&session, "select found_rows(), @@last_plan_from_cache"),
                    ["1 0"]
                );
            }
        }
    }
    assert_eq!(query(&session, "select id from fr_v1"), ["1", "2"]);
    unsupported(
        &session,
        "create view fr_v2 as select SQL_CALC_FOUND_ROWS id from fr_t limit 2",
    );
}

#[test]
fn sql_calc_found_rows_view_fallback_is_statement_local() {
    let (_domain, session) = CreateAnalyzeSession().unwrap();
    let exec = |sql: &str| {
        session
            .execute(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    };
    for sql in [
        "use test",
        "create table fr_t(id int primary key)",
        "insert into fr_t values (1),(2),(3),(4)",
        "create view fr_v_rand as select id from fr_t where rand() < 2",
        "create view fr_v_rand_nested as select id from fr_v_rand",
        "create table fr_fts(id int primary key, txt varchar(32))",
        "insert into fr_fts values (1, 'hello world'), (2, 'hello tidb')",
        "set tidb_opt_enable_alternative_logical_plans=ON",
        "set tidb_enable_prepared_plan_cache=ON",
        "set tidb_enable_noop_functions=ON",
        "prepare st_view from 'select SQL_CALC_FOUND_ROWS id from fr_v_rand_nested order by id limit 1'",
        "create sequence fr_seq",
        "create view fr_v_seq as select nextval(fr_seq) as n",
        "create view fr_v_seq_exists as select 1 as ok from dual where nextval(fr_seq) > 0",
    ] {
        exec(sql);
    }
    for mode in ["OFF", "ON", "WARN"] {
        exec(&format!("set tidb_enable_noop_functions={mode}"));
        for (sql, row) in [
            (
                "select SQL_CALC_FOUND_ROWS f.id from fr_fts f join fr_v_rand_nested v on f.id = v.id where match(f.txt) against ('hello') order by f.id limit 1",
                "1",
            ),
            ("execute st_view", "1"),
            ("execute st_view", "1"),
            (
                "select SQL_CALC_FOUND_ROWS t.id from fr_t t order by (select v.id from fr_v_rand_nested v where v.id = t.id limit 1), t.id limit 1",
                "1",
            ),
            (
                "select SQL_CALC_FOUND_ROWS (select n from fr_v_seq)",
                if mode == "WARN" { "3" } else { "1" },
            ),
            (
                "select SQL_CALC_FOUND_ROWS 1 from fr_t where exists (select 1 from fr_v_seq_exists) order by id limit 1",
                "1",
            ),
        ] {
            if mode == "OFF" {
                unsupported(&session, sql);
            } else {
                assert_eq!(query(&session, sql), [row], "{sql}");
                check_noop_warning(&session, mode);
                assert_eq!(query(&session, "select found_rows()"), ["1"]);
            }
        }
    }
    assert_eq!(query(&session, "select nextval(fr_seq)"), ["5"]);
    exec("set tidb_enable_noop_functions=OFF");
    unsupported(&session, "execute st_view");
    exec("create or replace view fr_v_rand as select id from fr_t");
    for mode in ["OFF", "ON"] {
        exec(&format!("set tidb_enable_noop_functions={mode}"));
        assert_eq!(query(&session, "execute st_view"), ["1"]);
        assert!(query(&session, "show warnings").is_empty());
        assert_eq!(query(&session, "select found_rows()"), ["4"]);
    }
}
