// Copyright 2026 AsterSQL.

use super::*;
use astersql_parser_mysql::r#type as mysql;

#[test]
fn resume_legacy_reorg_keeps_changing_objects_for_completion_and_rollback() {
    let mut old = ColumnInfo::default();
    old.ID = 1;
    old.SetType(mysql::TypeLong);
    let mut changing = old.clone();
    changing.ID = 2;
    for version in [JobVersion::V1, JobVersion::V2] {
        for state in [JobState::Running, JobState::Rollingback] {
            for stored in [MODIFY_TYPE_NONE, ModifyColumnType(mysql::TypeNull)] {
                let mut job = Job {
                    version,
                    state,
                    ..Default::default()
                };
                let mut args = Args {
                    column: Some(Box::new(old.clone())),
                    old_column_id: old.ID,
                    changing_column: Some(Box::new(changing.clone())),
                    changing_indexes: vec![astersql_meta_model::IndexInfo::default()],
                    modify_column_type: stored,
                    ..Default::default()
                };
                save_args(&mut job, &args).unwrap();
                args = decode(&job).unwrap();
                resolve_job_type(&mut job, &mut args, &TableInfo::default(), &old, &old).unwrap();
                let saved = decode(&job).unwrap();
                assert_eq!(saved.modify_column_type, MODIFY_TYPE_REORG);
                assert_eq!(saved.changing_column.unwrap().ID, 2);
                assert_eq!(saved.changing_indexes.len(), 1);
                assert_eq!(job.state, state);
            }
        }
    }
}

#[test]
fn modify_column_revalidates_changed_source_before_publication() {
    let mut old = ColumnInfo::default();
    old.SetType(mysql::TypeDate);
    let mut new = old.clone();
    new.SetType(mysql::TypeBit);
    for stored in [MODIFY_TYPE_NONE, MODIFY_TYPE_NO_REORG] {
        let mut job = Job {
            state: JobState::Running,
            ..Default::default()
        };
        let mut args = Args {
            modify_column_type: stored,
            ..Default::default()
        };
        assert!(
            resolve_job_type(&mut job, &mut args, &TableInfo::default(), &old, &new)
                .unwrap_err()
                .contains("currently unsupported")
        );
        assert_eq!(job.state, JobState::Cancelled);
        job.state = JobState::Rollingback;
        args.modify_column_type = MODIFY_TYPE_REORG;
        resolve_job_type(&mut job, &mut args, &TableInfo::default(), &old, &new).unwrap();
        assert_eq!(job.state, JobState::Rollingback);
    }
}

#[test]
fn modify_column_reorg_scheduling_survives_source_drift() {
    let mut column = ColumnInfo::default();
    column.SetType(mysql::TypeNewDecimal);
    column.SetFlen(10);
    column.SetDecimal(2);
    let table = TableInfo::default();
    let mut job = Job {
        tp: astersql_meta_model::group_3::ACTION_MODIFY_COLUMN,
        ..Default::default()
    };
    prepare_modify_job(&mut job, &table, &column, &column, MODIFY_TYPE_NO_REORG).unwrap();
    assert!(!job.may_need_reorg());
    prepare_modify_job(&mut job, &table, &column, &column, MODIFY_TYPE_NONE).unwrap();
    assert!(job.may_need_reorg());
    let mut changed = column.clone();
    changed.SetDecimal(3);
    let mut args = Args::default();
    resolve_job_type(&mut job, &mut args, &table, &changed, &column).unwrap();
    assert_eq!(args.modify_column_type, MODIFY_TYPE_REORG);
}
