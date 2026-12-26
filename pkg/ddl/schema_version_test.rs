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

use crate::schema_version::{
    RESERVED_GLOBAL_ID_LOWER_BOUND, RESERVED_GLOBAL_ID_UPPER_BOUND,
    should_check_assumed_server_for_kernel,
};
use astersql_meta_model::group_3::Job;

#[test]
fn test_should_check_assumed_server_matches_go_kernel_and_id_boundaries() {
    for table_id in [
        100,
        RESERVED_GLOBAL_ID_LOWER_BOUND,
        RESERVED_GLOBAL_ID_LOWER_BOUND + 1,
        RESERVED_GLOBAL_ID_UPPER_BOUND,
        RESERVED_GLOBAL_ID_UPPER_BOUND + 1,
    ] {
        let job = Job {
            schema_id: RESERVED_GLOBAL_ID_UPPER_BOUND,
            table_id,
            ..Default::default()
        };
        assert!(!should_check_assumed_server_for_kernel(&job, true));
    }

    for (table_id, expected) in [
        (100, false),
        (RESERVED_GLOBAL_ID_LOWER_BOUND, false),
        (RESERVED_GLOBAL_ID_LOWER_BOUND + 1, true),
        (RESERVED_GLOBAL_ID_UPPER_BOUND, true),
        (RESERVED_GLOBAL_ID_UPPER_BOUND + 1, false),
    ] {
        let job = Job {
            schema_id: RESERVED_GLOBAL_ID_UPPER_BOUND,
            table_id,
            ..Default::default()
        };
        assert_eq!(
            should_check_assumed_server_for_kernel(&job, false),
            expected,
            "table ID {table_id}"
        );
    }
}

#[test]
fn test_should_check_assumed_server_before_schema_reload() {
    for legacy in [false, true] {
        let schema_id = if legacy {
            1
        } else {
            astersql_meta_metadef::SystemDatabaseID
        };
        for (db, table_id, schema_name, table_name, expected) in [
            (
                schema_id,
                if legacy {
                    9999
                } else {
                    astersql_meta_metadef::TiDBTableID
                },
                "mysql",
                "tidb",
                true,
            ),
            (schema_id, 10001, "mysql", "tidb_import_jobs", legacy),
            (schema_id, 10000, "mysql", "custom_table", false),
            (2, 10001, "test", "tidb_import_jobs", false),
            (schema_id, 0, "", "", false),
            (0, 100, "", "", false),
            (
                schema_id,
                RESERVED_GLOBAL_ID_LOWER_BOUND + 1,
                "",
                "",
                !legacy,
            ),
        ] {
            let job = Job {
                schema_id: db,
                table_id,
                schema_name: schema_name.into(),
                table_name: table_name.into(),
                ..Default::default()
            };
            assert!(!should_check_assumed_server_for_kernel(&job, true));
            assert_eq!(
                should_check_assumed_server_for_kernel(&job, false),
                expected
            );
            assert_eq!(
                crate::schema_version::should_check_assumed_server(&job),
                expected && astersql_config_kerneltype::IsNextGen()
            );
        }
    }
}

#[test]
fn involving_schema_alone_does_not_require_assumed_server() {
    let mut job = Job {
        table_id: 100,
        ..Default::default()
    };
    job.involving_schema_info
        .push(astersql_meta_model::group_3::InvolvingSchemaInfo {
            database: "mysql".into(),
            table: "tidb".into(),
            ..Default::default()
        });
    assert!(!should_check_assumed_server_for_kernel(&job, false));
}
