// Copyright 2026 AsterSQL.

use crate::{Plan, QuerySource, ShouldUseAsyncPrepare};
use astersql_config as config;
use astersql_config_deploymode as mode;
use std::sync::Arc;

#[test]
fn TestShouldUseAsyncPrepare() {
    assert!(!ShouldUseAsyncPrepare(None));
    assert!(!ShouldUseAsyncPrepare(Some(&Plan::default())));
    let mut plan = Plan {
        CloudStorageURI: "s3://bucket/path".into(),
        ..Default::default()
    };
    if astersql_config_kerneltype::IsClassic() {
        assert!(!ShouldUseAsyncPrepare(Some(&plan)));
        return;
    }
    struct Restore(mode::Mode, Arc<config::Config>);
    impl Drop for Restore {
        fn drop(&mut self) {
            mode::Set(self.0).unwrap();
            config::store_global_config((*self.1).clone());
        }
    }
    let _restore = Restore(mode::Get(), config::get_global_config());
    for (mode, deploy, limit, expected) in [
        (mode::Premium, config::DeployMode::Premium, 0, true),
        (
            mode::PremiumReserved,
            config::DeployMode::PremiumReserved,
            0,
            true,
        ),
        (mode::Starter, config::DeployMode::Starter, 0, false),
        (mode::Starter, config::DeployMode::Starter, 1, false),
    ] {
        mode::Set(mode).unwrap();
        config::update_global(|c| {
            c.deploy_mode = deploy;
            c.starter_params.max_import_data_size = limit;
        });
        assert_eq!(ShouldUseAsyncPrepare(Some(&plan)), expected);
        let guard = astersql_testkit_testfailpoint::enable(
            "github.com/pingcap/tidb/pkg/executor/importer/mockDisableAsyncPrepare",
            "return",
        );
        assert!(!ShouldUseAsyncPrepare(Some(&plan)));
        drop(guard);
        plan.QuerySource = Some(Arc::new(QuerySource {
            ReadTS: 1,
            SchemaVersion: 1,
            EncodeTimestamp: 1,
            Tables: vec![],
            SessionStates: Default::default(),
            InMViewMaintenance: true,
        }));
        assert!(!ShouldUseAsyncPrepare(Some(&plan)));
        plan.QuerySource = None;
    }
}
