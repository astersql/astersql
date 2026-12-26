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

use std::sync::Mutex;

static EXECUTED_UPGRADES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn record_upgrade(name: &str) {
    EXECUTED_UPGRADES
        .lock()
        .expect("upgrade action recorder lock")
        .push(name.to_owned());
}

#[test]
fn upgrade_to_ver_functions_check() {
    crate::upgrade_def::installUpgradeAction(record_upgrade)
        .expect("upgrade action recorder should only be installed once");

    let (domain, session) = crate::runtime::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    let mut last_version = 0;
    let mut first_version_after_reserved_range = None;
    let mut first_version_after_second_reserved_range = None;
    for versioned_upgrade in crate::upgrade_def::upgradeToVerFunctions.iter() {
        assert!(
            versioned_upgrade.version > last_version,
            "upgradeToVerFunctions should be in ascending order: {} follows {last_version}",
            versioned_upgrade.version
        );
        last_version = versioned_upgrade.version;
        if last_version > 256 && first_version_after_reserved_range.is_none() {
            first_version_after_reserved_range = Some(last_version);
        }
        if last_version > 285 && first_version_after_second_reserved_range.is_none() {
            first_version_after_second_reserved_range = Some(last_version);
        }

        EXECUTED_UPGRADES
            .lock()
            .expect("upgrade action recorder lock")
            .clear();
        if last_version == crate::upgrade_def::version322 {
            // This entry executes SQL directly, covered by the restart matrix.
            continue;
        }
        (versioned_upgrade.function)(&session, last_version);
        let expected_name = format!("upgradeToVer{}", versioned_upgrade.version);
        assert_eq!(
            EXECUTED_UPGRADES
                .lock()
                .expect("upgrade action recorder lock")
                .as_slice(),
            [expected_name],
            "function name should match upgradeToVer pattern"
        );
    }

    domain.close();
    assert_eq!(first_version_after_reserved_range, Some(277));
    assert_eq!(first_version_after_second_reserved_range, Some(316));

    // SAFETY: tests do not mutate the bootstrap version; this mirrors Go's
    // final comparison with currentBootstrapVersion.
    assert_eq!(
        unsafe { crate::upgrade_def::currentBootstrapVersion },
        last_version
    );
}

#[test]
fn test_upgrade_to_ver322_storage_class_transition_history() {
    use crate::session_nextgen_test::{
        move_mysql_to_legacy, upgrade_domain, with_starter_if_nextgen,
    };
    use astersql_meta_metadef as def;
    use std::sync::Arc;

    with_starter_if_nextgen(|| {
        for legacy in [false, true] {
            let nextgen = astersql_config_kerneltype::IsNextGen();
            if legacy && !nextgen {
                continue;
            }
            let domain = upgrade_domain();
            let handle = domain.storage_handle();
            let session = crate::runtime::ConcreteSession::new(domain.clone());
            session.execute("UPDATE mysql.tidb SET variable_value='321' WHERE variable_name='tidb_server_version'").unwrap();
            drop(session);
            domain.close();
            handle.with_storage(|store| {
                let mut txn = store.Begin(&[]).unwrap();
                if nextgen {
                    astersql_meta::TransactionMutator::new(txn.as_mut())
                        .drop_table_only(
                            def::SystemDatabaseID,
                            def::TiDBStorageClassTransitionHistoryTableID,
                        )
                        .unwrap();
                    if legacy {
                        move_mysql_to_legacy(txn.as_mut());
                    }
                }
                txn.Set(
                    astersql_meta::transaction_meta_string_key(b"BootstrapKey"),
                    b"321".to_vec(),
                )
                .unwrap();
                txn.Commit(&astersql_kv::Context::default()).unwrap();
            });
            let restarted = Arc::new(astersql_domain::Domain::new_with_storage_handle(
                handle,
                Arc::new(astersql_domain::KvInfoSchemaLoader::new()),
                astersql_domain::DomainConfig::default(),
            ));
            restarted.init().unwrap();
            let session = crate::runtime::BootstrapCanonicalDomain(restarted.clone()).unwrap();
            let lookup = || {
                restarted.table_by_name("mysql", def::TiDBStorageClassTransitionHistoryTableName)
            };
            if legacy {
                let table = lookup().unwrap();
                assert_eq!(table.DBID, 1);
                assert!(table.ID > 0 && table.ID < def::ReservedGlobalIDLowerBound);
                session
                    .execute("SELECT * FROM mysql.tidb_storage_class_transition_history")
                    .unwrap();
                let migration = crate::upgrade_def::upgradeToVerFunctions
                    .iter()
                    .find(|entry| entry.version == crate::upgrade_def::version322)
                    .unwrap();
                (migration.function)(&session, crate::upgrade_def::version321);
                assert_eq!(lookup().unwrap().ID, table.ID);
            } else {
                assert!(lookup().is_err());
            }
            let mut rows = session.execute("SELECT variable_value FROM mysql.tidb WHERE variable_name='tidb_server_version'").unwrap();
            let version = rows[0].next_row().unwrap().unwrap()[0]
                .parse::<i64>()
                .unwrap();
            assert_eq!(version, unsafe {
                crate::upgrade_def::currentBootstrapVersion
            });
            assert!(version > 321);
            restarted.close();
        }
    });
}
