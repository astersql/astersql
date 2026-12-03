// Copyright 2026 AsterSQL.

use astersql_dumpling_export::{self as export, CompressType};

use crate::config_flags::{DefineFlags, ParseFromFlags};
use crate::stubs::FlagSet;

#[test]
fn test_ask_password_flags_cli() {
    for (args, ask, password, error) in [
        (&["-a"][..], true, "", None),
        (&["--ask-password"][..], true, "", None),
        (
            &["--ask-password=false", "-p", "secret"][..],
            false,
            "secret",
            None,
        ),
        (&["-p", "secret"][..], false, "secret", None),
        (&["--password="][..], false, "", None),
        (
            &["-a", "-p", "secret"][..],
            true,
            "",
            Some("--ask-password cannot be combined with --password"),
        ),
        (
            &["--password=", "--ask-password"][..],
            true,
            "",
            Some("--ask-password cannot be combined with --password"),
        ),
        (
            &["--dump-service=unix:///tmp/dumper.sock", "-a"][..],
            true,
            "",
            Some("--ask-password cannot be combined with --dump-service"),
        ),
    ] {
        let mut flags = FlagSet::new();
        DefineFlags(&mut flags);
        flags
            .Parse(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
            .unwrap();
        let mut conf = export::DefaultConfig();
        let result = ParseFromFlags(&mut conf, &flags);
        if let Some(expected) = error {
            let err = result.unwrap_err();
            assert_eq!(err, expected);
            assert!(!err.contains("secret"));
        } else {
            result.unwrap();
            assert_eq!(flags.GetBool("ask-password").unwrap(), ask);
            assert_eq!(conf.Password, password);
        }
    }
}

fn parse_compress(value: &str) -> Result<CompressType, String> {
    let mut flags = FlagSet::new();
    DefineFlags(&mut flags);
    flags.Parse(&["--compress".into(), value.into()])?;
    let mut conf = export::DefaultConfig();
    ParseFromFlags(&mut conf, &flags)?;
    Ok(conf.CompressType)
}

#[test]
fn compress_flag_matches_go_accepted_values() {
    assert_eq!(parse_compress("zst").unwrap(), CompressType::Zstd);
    assert!(parse_compress("none").is_err());
    assert!(parse_compress("uncompressed").is_err());
    assert!(parse_compress("GZIP").is_err());
}

#[test]
fn column_filters_cli_preserves_inline_toml_and_repeated_priority() {
    let mut flags = FlagSet::new();
    DefineFlags(&mut flags);
    flags
        .Parse(&[
            "--column-filter".into(),
            r#"{matcher=["db.*"],columns=["*","!c*"]}"#.into(),
            "--column-filter".into(),
            r#"{matcher=["db.t"],columns=["c2"]}"#.into(),
        ])
        .unwrap();
    let mut conf = export::DefaultConfig();
    ParseFromFlags(&mut conf, &flags).unwrap();
    assert_eq!(conf.columnFilter.Filters.len(), 2);
    assert_eq!(
        conf.columnFilter
            .applyToColumns("DB", "T", &["c1".into(), "C2".into(), "d".into()])
            .unwrap(),
        (vec!["C2".into(), "d".into()], vec![1, 2])
    );
}

#[test]
fn column_filters_cli_file_conflict_and_sql_validation() {
    let path = std::env::temp_dir().join(format!("column-filter-cli-{}.toml", std::process::id()));
    std::fs::write(&path, "[[filters]]\nmatcher=['db.t']\ncolumns=['name']").unwrap();
    for (args, expected) in [
        (
            vec!["--column-filter-file".into(), path.to_str().unwrap().into()],
            "",
        ),
        (
            vec![
                "--column-filter-file".into(),
                path.to_str().unwrap().into(),
                "--column-filter".into(),
                r#"{matcher=["*.*"],columns=["*"]}"#.into(),
            ],
            "both --column-filter and --column-filter-file",
        ),
        (
            vec![
                "--column-filter-file".into(),
                path.to_str().unwrap().into(),
                "--sql".into(),
                "select * from t".into(),
            ],
            "both --sql and --column-filter-file",
        ),
    ] {
        let mut flags = FlagSet::new();
        DefineFlags(&mut flags);
        flags.Parse(&args).unwrap();
        let mut conf = export::DefaultConfig();
        let result = ParseFromFlags(&mut conf, &flags);
        if expected.is_empty() {
            result.unwrap();
            assert_eq!(
                conf.columnFilter
                    .applyToColumns("db", "t", &["id".into(), "name".into()])
                    .unwrap()
                    .0,
                vec!["name"]
            );
        } else {
            assert!(result.unwrap_err().contains(expected));
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn session_param_keys_are_normalized() {
    for value in [
        "SQL_MODE=ANSI_QUOTES",
        "SQL_MODE=ANSI_QUOTES,CHARACTER_SET_CLIENT=latin1",
    ] {
        let mut flags = FlagSet::new();
        DefineFlags(&mut flags);
        flags.Parse(&["--params".into(), value.into()]).unwrap();
        let mut conf = export::DefaultConfig();
        ParseFromFlags(&mut conf, &flags).unwrap();
        assert_eq!(
            conf.SessionParams.get("sql_mode").map(String::as_str),
            Some("ANSI_QUOTES")
        );
        assert!(!conf.SessionParams.contains_key("SQL_MODE"));
        if value.contains("CHARACTER_SET_CLIENT") {
            assert_eq!(
                conf.SessionParams
                    .get("character_set_client")
                    .map(String::as_str),
                Some("latin1")
            );
            assert!(!conf.SessionParams.contains_key("CHARACTER_SET_CLIENT"));
        }
    }
}

#[test]
fn test_dump_service_flag_through_cli_parser() {
    let mut flags = FlagSet::new();
    DefineFlags(&mut flags);
    flags
        .Parse(&["--dump-service=unix:///tmp/export.sock".into()])
        .unwrap();
    let mut config = export::DefaultConfig();
    ParseFromFlags(&mut config, &flags).unwrap();
    assert_eq!(config.DumpService, "unix:///tmp/export.sock");

    let mut flags = FlagSet::new();
    DefineFlags(&mut flags);
    flags
        .Parse(&[
            "--dump-service=unix:///tmp/export.sock".into(),
            "-h".into(),
            "127.0.0.1".into(),
        ])
        .unwrap();
    assert_eq!(
        ParseFromFlags(&mut config, &flags).unwrap_err(),
        "--host cannot be combined with --dump-service"
    );
}
