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

use astersql_session::runtime::CreateAnalyzeSession;
use astersql_session::testutil::TestSession;

// A separate test binary isolates the global switch from other bootstrap tests.
#[test]
#[allow(non_snake_case)]
fn TestMaintenanceModeSQL() {
    astersql_config::update_global(|config| {
        config.maintenance_mode = true;
        config.enable_table_lock = true;
    });
    let (_domain, session) = CreateAnalyzeSession().unwrap();
    let exec = |sql: &str| {
        session
            .execute(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    };
    exec("use test");
    let enabled_ddl = || {
        exec("create table starter_enabled (a int)");
        exec("alter table starter_enabled add column b int");
        exec("drop table starter_enabled");
    };
    if astersql_config_kerneltype::IsClassic() {
        enabled_ddl();
        return;
    }
    session.SetInRestrictedSQL(true);
    for sql in [
        "create table starter_target (a int)",
        "create table starter_source (a int)",
        "alter table starter_source add column upgrade_column int",
        "alter table starter_source drop column upgrade_column",
    ] {
        assert!(exec(sql).is_empty());
    }
    session.SetInRestrictedSQL(false);
    let rejected = |sql: &str, operation: &str| {
        let error = session.execute(sql).err().expect(sql);
        let expected = format!(
            "[executor:8277]During the maintenance window, {operation} is currently unavailable. It will be available after maintenance finishes"
        );
        assert!(error.to_string().contains(&expected), "{sql}: {error}");
    };
    for sql in [
        "create table starter_rejected (a int)",
        "alter table starter_target add column b int",
        "alter table starter_target add column b int, add column c int",
        "drop table starter_target",
        "create database starter_rejected_db",
        "create global temporary table starter_global_temp (a int) on commit delete rows",
        "explain analyze alter table starter_target add column b int",
        "lock tables starter_target write",
    ] {
        rejected(sql, "DDL");
    }
    exec("prepare starter_ddl from 'create table starter_prepared (a int)'");
    rejected("execute starter_ddl", "DDL");
    exec("deallocate prepare starter_ddl");
    let id = session
        .PrepareStmt("create table starter_binary_prepared (a int)")
        .unwrap();
    let error = session
        .ExecutePreparedStmt(id, &[])
        .err()
        .expect("binary prepared DDL");
    assert!(
        error
            .to_string()
            .contains("[executor:8277]During the maintenance window, DDL")
    );
    for name in [
        "starter_rejected",
        "starter_prepared",
        "starter_binary_prepared",
    ] {
        assert!(
            exec(&format!("show tables like '{name}'"))[0]
                .Next()
                .unwrap()
                .is_none()
        );
    }
    let scalar = |sql: &str| exec(sql)[0].Next().unwrap().unwrap()[0].clone();
    assert_eq!(
        scalar(
            "select count(*) from information_schema.columns where table_schema = 'test' and table_name = 'starter_target'"
        ),
        "1"
    );
    exec("create temporary table starter_temp (a int)");
    exec("insert into starter_temp values (1)");
    assert_eq!(scalar("select * from starter_temp"), "1");
    exec("drop temporary table starter_temp");
    exec("unlock tables");
    exec("insert into starter_source values (1)");
    exec("update starter_source set a = 2");
    assert_eq!(scalar("select * from starter_source"), "2");
    exec("delete from starter_source");
    session.SetInMViewMaintenance(true);
    for sql in [
        "import into starter_target from 's3://bucket/disabled.csv'",
        "import into starter_target from 's3://bucket/disabled.csv' with detached",
        "import into starter_target from select * from starter_source with disable_precheck",
        "explain analyze import into starter_target from select * from starter_source with disable_precheck",
    ] {
        rejected(sql, "IMPORT INTO");
    }
    assert!(session.LastImportPlanPathForTest().is_none());
    assert!(
        exec("explain import into starter_target from select * from starter_source")[0]
            .Next()
            .unwrap()
            .is_some()
    );
    assert!(exec("show import jobs")[0].Next().unwrap().is_none());
    for table in ["tidb_global_task", "tidb_global_task_history"] {
        assert_eq!(scalar(&format!("select count(*) from mysql.{table}")), "0");
    }
    session.SetInMViewMaintenance(false);
    astersql_config::update_global(|config| config.maintenance_mode = false);
    enabled_ddl();
}
