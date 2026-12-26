// Copyright 2026 AsterSQL.

use super::domain_sysvars::{
    DomainSysVars, DynamicOption, PD_ENABLE_FOLLOWER_HANDLE_REGION, TIDB_ENABLE_BATCH_QUERY_REGION,
    TIDB_ENABLE_TSO_FOLLOWER_PROXY, TIDB_TSO_CLIENT_BATCH_MAX_WAIT_TIME, TIDB_TSO_CLIENT_RPC_MODE,
};

#[test]
fn pd_dynamic_options_match_go_parsing_and_duration_units() {
    let vars = DomainSysVars::default();

    vars.set_pd_client_dynamic_option(TIDB_TSO_CLIENT_BATCH_MAX_WAIT_TIME, "1.25")
        .unwrap();
    assert_eq!(
        vars.option(TIDB_TSO_CLIENT_BATCH_MAX_WAIT_TIME),
        Some(DynamicOption::DurationNanos(1_250_000))
    );

    vars.set_pd_client_dynamic_option(TIDB_TSO_CLIENT_BATCH_MAX_WAIT_TIME, "-0.5")
        .unwrap();
    assert_eq!(
        vars.option(TIDB_TSO_CLIENT_BATCH_MAX_WAIT_TIME),
        Some(DynamicOption::DurationNanos(-500_000))
    );

    for name in [
        TIDB_ENABLE_TSO_FOLLOWER_PROXY,
        PD_ENABLE_FOLLOWER_HANDLE_REGION,
        TIDB_ENABLE_BATCH_QUERY_REGION,
    ] {
        vars.set_pd_client_dynamic_option(name, "not-on").unwrap();
        assert_eq!(vars.option(name), Some(DynamicOption::Bool(false)));
    }
}

#[test]
fn rpc_mode_matches_go_case_sensitive_constants() {
    let vars = DomainSysVars::default();

    for (value, concurrency) in [("DEFAULT", 1), ("PARALLEL", 2), ("PARALLEL-FAST", 4)] {
        vars.set_pd_client_dynamic_option(TIDB_TSO_CLIENT_RPC_MODE, value)
            .unwrap();
        assert_eq!(
            vars.option(TIDB_TSO_CLIENT_RPC_MODE),
            Some(DynamicOption::Integer(concurrency))
        );
    }

    assert_eq!(
        vars.set_pd_client_dynamic_option(TIDB_TSO_CLIENT_RPC_MODE, "parallel"),
        Err(format!(
            "wrong value for {TIDB_TSO_CLIENT_RPC_MODE}: parallel"
        ))
    );
    assert_eq!(
        vars.option(TIDB_TSO_CLIENT_RPC_MODE),
        Some(DynamicOption::Integer(4))
    );
}

#[test]
fn scalar_callbacks_do_not_add_clamping_absent_from_go() {
    let vars = DomainSysVars::default();

    vars.set_stats_cache_capacity(-7);
    assert_eq!(vars.stats_cache_capacity(), -7);

    vars.set_circuit_breaker_error_rate_ratio(101);
    assert_eq!(vars.circuit_breaker_error_rate_ratio(), 101);
}

#[test]
fn test_init_domain_sys_vars_commit_cf72743() {
    use astersql_mvservice::{
        server_maintainer::{Cancellation, ServerDiscovery, ServerInfo},
        service::MVMetricsReporter,
        task_handler::{MVTaskHandler, SessionPool},
    };
    use astersql_sessionctx_vardef::{TiDBMLogPurgeHistTime, TiDBMViewRefreshHistTime};
    use astersql_store_mockstore_mockstorage::{KVStore, NewMockStorage};
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    struct Helper;
    impl SessionPool for Helper {}
    impl MVTaskHandler for Helper {}
    impl MVMetricsReporter for Helper {}
    impl ServerDiscovery for Helper {
        fn get_server_info(&self) -> Result<ServerInfo, String> {
            Ok(ServerInfo::default())
        }
        fn get_all_server_info(
            &self,
            _: &Cancellation,
        ) -> Result<BTreeMap<String, ServerInfo>, String> {
            Ok(BTreeMap::new())
        }
    }
    let storage =
        Arc::try_unwrap(NewMockStorage(KVStore::NewMemoryWithWallClockTSO(), None).unwrap())
            .unwrap_or_else(|_| panic!("mock storage retained"));
    let domain = crate::Domain::new_mock(storage, Arc::new(crate::KvInfoSchemaLoader::default()));
    domain.set_global_system_variable(TiDBMViewRefreshHistTime, "48");
    domain.set_global_system_variable(TiDBMLogPurgeHistTime, "72");
    let helper = Arc::new(Helper);
    domain.register_mv_service(helper.clone(), helper).unwrap();
    let service = domain.get_mv_service().unwrap();
    let hours = |value: u64| Duration::from_secs(value * 3600);
    assert_eq!(service.history_gc_retentions(), (hours(48), hours(72)));
    domain.set_global_system_variable(TiDBMLogPurgeHistTime, "1");
    assert_eq!(service.history_gc_retentions(), (hours(48), hours(1)));
    domain.close();
}
