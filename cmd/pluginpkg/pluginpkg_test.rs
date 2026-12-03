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

use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};

use serde_json::json;

use crate::pluginpkg::{decode_manifest_toml, execute_code_template, run_with};
use crate::stubs::{Capture, FixedClock, Flags, MemFs, ScriptedRunner};

const SAMPLE_MANIFEST: &str = r#"
name = "conn_ip_example"
kind = "Audit"
description = "test"
version = "1"
license = ""
export = []
"#;

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_string();
    }
    String::new()
}

#[test]
fn range_item_fields_do_not_fall_back_to_manifest_root() {
    let mut manifest = decode_manifest_toml(SAMPLE_MANIFEST).unwrap();
    manifest.insert("buildTime".into(), json!("t"));
    manifest.insert("extPoint".into(), json!("RootExtPoint"));
    manifest.insert("impl".into(), json!("RootImpl"));
    manifest.insert("export".into(), json!([{}]));

    let generated = execute_code_template(&manifest).unwrap();

    assert!(generated.contains("<no value>: <no value>,"));
    assert!(!generated.contains("RootExtPoint: RootImpl,"));
}

#[test]
fn template_failure_happens_after_gen_file_creation_and_keeps_partial_output() {
    let fs = MemFs::new();
    let pkg = "/plugins/conn_ip_example";
    fs.put(
        &format!("{pkg}/manifest.toml"),
        SAMPLE_MANIFEST.replace("export = []", "export = \"not iterable\""),
    );
    let runner = ScriptedRunner::new();
    let clock = FixedClock { value: "t".into() };
    let mut log = Capture::new();
    let mut stdout = Capture::new();

    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        run_with(
            Flags {
                pkg_dir: pkg.into(),
                out_dir: "/out".into(),
                ..Flags::default()
            },
            &fs,
            &runner,
            &clock,
            &mut log,
            &mut stdout,
            "pluginpkg",
        );
    }));

    assert!(
        result.is_err(),
        "Go text/template rejects range over a string"
    );
    assert!(
        log.string()
            .contains("generate code failure during generating code")
    );
    assert!(runner.commands().is_empty());
    let partial = fs
        .get_string(&format!("{pkg}/conn_ip_example.gen.go"))
        .expect("Go opens gen.go before template execution and os.Exit skips defer");
    assert!(
        partial.contains("package main"),
        "partial template output: {partial:?}"
    );
}

struct FilePresenceWriter {
    fs: MemFs,
    path: String,
    saw_write_while_present: bool,
}

impl Write for FilePresenceWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.saw_write_while_present |= self.fs.get(&self.path).is_some();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn deferred_remove_runs_after_manifest_output() {
    let fs = MemFs::new();
    let pkg = "/plugins/conn_ip_example";
    let gen_path = format!("{pkg}/conn_ip_example.gen.go");
    fs.put(&format!("{pkg}/manifest.toml"), SAMPLE_MANIFEST);
    let runner = ScriptedRunner::new();
    let clock = FixedClock { value: "t".into() };
    let mut log = Capture::new();
    let mut stdout = FilePresenceWriter {
        fs: fs.clone(),
        path: gen_path.clone(),
        saw_write_while_present: false,
    };

    run_with(
        Flags {
            pkg_dir: pkg.into(),
            out_dir: "/out".into(),
            ..Flags::default()
        },
        &fs,
        &runner,
        &clock,
        &mut log,
        &mut stdout,
        "pluginpkg",
    );

    assert!(
        stdout.saw_write_while_present,
        "Go defer runs only when main returns"
    );
    assert!(fs.get(&gen_path).is_none());
}

#[test]
fn non_string_manifest_name_panics_instead_of_using_controlled_exit() {
    let fs = MemFs::new();
    let pkg = "/plugins/conn_ip_example";
    fs.put(
        &format!("{pkg}/manifest.toml"),
        SAMPLE_MANIFEST.replace("name = \"conn_ip_example\"", "name = 1"),
    );
    let runner = ScriptedRunner::new();
    let clock = FixedClock { value: "t".into() };
    let mut log = Capture::new();
    let mut stdout = Capture::new();

    let payload = panic::catch_unwind(AssertUnwindSafe(|| {
        run_with(
            Flags {
                pkg_dir: pkg.into(),
                out_dir: "/out".into(),
                ..Flags::default()
            },
            &fs,
            &runner,
            &clock,
            &mut log,
            &mut stdout,
            "pluginpkg",
        );
    }))
    .expect_err("Go manifest[\"name\"].(string) panics");

    let message = panic_message(payload);
    assert!(message.contains("interface conversion"), "panic: {message}");
    assert!(!log.string().contains("plugin package must be same"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod workspace_cleanup {
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::stubs::{Error, Result, Runner};

    #[derive(Clone, Copy)]
    enum Workspace {
        Normal,
        Missing,
        ReplacedWithFile,
        ReadOnly,
    }

    struct CleanupRunner {
        workspace: Workspace,
        failed_command: Option<&'static str>,
        path: RefCell<Option<PathBuf>>,
        permission_denied: Cell<bool>,
        build_called: Cell<bool>,
    }

    impl Runner for CleanupRunner {
        fn output(&self, _: &str, args: &[String], _: &str, env: &[String]) -> Result<String> {
            match (args[0].as_str(), args[1].as_str()) {
                ("env", "GOWORK") => Ok("off".into()),
                ("env", "GOMOD") => Ok("/plugins/conn_ip_example/go.mod".into()),
                ("list", "-m") => Ok("/modules/tidb".into()),
                ("work", "init") => {
                    let work_file = Path::new(env[1].strip_prefix("GOWORK=").unwrap());
                    let path = work_file.parent().unwrap();
                    *self.path.borrow_mut() = Some(path.to_path_buf());
                    fs::write(work_file, "go 1.23\n").unwrap();
                    match self.workspace {
                        Workspace::Normal => {}
                        Workspace::Missing => fs::remove_dir_all(path).unwrap(),
                        Workspace::ReplacedWithFile => {
                            fs::remove_dir_all(path).unwrap();
                            fs::write(path, "").unwrap();
                        }
                        Workspace::ReadOnly => {
                            let probe = path.join("permission-probe");
                            fs::write(&probe, "").unwrap();
                            fs::set_permissions(path, fs::Permissions::from_mode(0o500)).unwrap();
                            // Privileged test processes can delete entries in mode-0500 directories.
                            if let Err(err) = fs::remove_file(probe) {
                                assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
                                self.permission_denied.set(true);
                            }
                        }
                    }
                    if self.failed_command == Some("go work init") {
                        return Err(Error::exit("workspace init failed"));
                    }
                    Ok(String::new())
                }
                _ => panic!("unexpected Go command: {args:?}"),
            }
        }

        fn run(&self, _: &str, args: &[String], _: &str, _: &[String]) -> Result<()> {
            assert_eq!(args[0], "build");
            self.build_called.set(true);
            if self.failed_command == Some("go build") {
                return Err(Error::exit("plugin build failed"));
            }
            Ok(())
        }
    }

    impl Drop for CleanupRunner {
        fn drop(&mut self) {
            if let Some(path) = self.path.get_mut().as_ref().filter(|path| path.exists()) {
                if path.is_dir() {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
                    fs::remove_dir_all(path).unwrap();
                } else {
                    fs::remove_file(path).unwrap();
                }
            }
        }
    }

    fn check_cleanup(workspace: Workspace, failed_command: Option<&'static str>) {
        let pkg = "/plugins/conn_ip_example";
        let fs = MemFs::new();
        fs.put(&format!("{pkg}/manifest.toml"), SAMPLE_MANIFEST);
        let runner = CleanupRunner {
            workspace,
            failed_command,
            path: RefCell::default(),
            permission_denied: Cell::default(),
            build_called: Cell::default(),
        };
        let mut log = Capture::new();
        let mut stdout = Capture::new();
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            run_with(
                Flags {
                    pkg_dir: pkg.into(),
                    out_dir: "/out".into(),
                    ..Flags::default()
                },
                &fs,
                &runner,
                &FixedClock { value: "t".into() },
                &mut log,
                &mut stdout,
                "pluginpkg",
            );
        }));

        let log = log.string();
        let cleanup_log = "remove temporary plugin workspace failure: ";
        let workspace_exists = runner.path.borrow().as_ref().unwrap().exists();
        assert_eq!(
            log.matches(cleanup_log).count(),
            usize::from(runner.permission_denied.get()),
            "{log}"
        );
        assert_eq!(workspace_exists, runner.permission_denied.get());
        if runner.permission_denied.get() {
            assert!(log.starts_with(cleanup_log), "{log}");
            assert!(
                log.lines().next().unwrap().contains("Permission denied"),
                "{log}"
            );
        }
        assert_eq!(
            runner.build_called.get(),
            failed_command != Some("go work init")
        );
        let generated_path = format!("{pkg}/conn_ip_example.gen.go");
        if let Some(command) = failed_command {
            assert_eq!(
                panic_message(result.unwrap_err()),
                "pluginpkg-exit: go build"
            );
            let error = if command == "go work init" {
                "workspace init failed"
            } else {
                "plugin build failed"
            };
            assert!(log.contains("compile plugin source code failure"), "{log}");
            assert!(log.contains(error), "{log}");
            assert!(stdout.string().is_empty());
            assert!(fs.get(&generated_path).is_some());
        } else {
            result.unwrap();
            assert!(stdout.string().contains("success."));
            assert!(fs.get(&generated_path).is_none());
        }
    }

    #[test]
    fn test_build_plugin_commit_ca7913d_reports_cleanup_failure_and_preserves_result() {
        check_cleanup(Workspace::ReadOnly, None);
        check_cleanup(Workspace::ReadOnly, Some("go build"));
        check_cleanup(Workspace::ReadOnly, Some("go work init"));
    }

    #[test]
    fn test_build_plugin_commit_ca7913d_cleans_workspace_on_success_and_init_error() {
        check_cleanup(Workspace::Normal, None);
        check_cleanup(Workspace::Normal, Some("go work init"));
        check_cleanup(Workspace::Missing, None);
        check_cleanup(Workspace::ReplacedWithFile, None);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod TestBuildPluginWithTiDBReplacements {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use super::{Capture, FixedClock, Flags, MemFs, SAMPLE_MANIFEST, ScriptedRunner, run_with};
    use crate::stubs::{Error, OsFs, ProdRunner, Result, Runner};

    struct FixtureRunner(Vec<String>);

    impl Runner for FixtureRunner {
        fn run(&self, program: &str, args: &[String], dir: &str, env: &[String]) -> Result<()> {
            ProdRunner.run(program, args, dir, &[self.0.as_slice(), env].concat())
        }

        fn output(
            &self,
            program: &str,
            args: &[String],
            dir: &str,
            env: &[String],
        ) -> Result<String> {
            ProdRunner.output(program, args, dir, &[self.0.as_slice(), env].concat())
        }
    }

    fn go(dir: &Path, env: &[String], args: &[&str]) -> Vec<u8> {
        let mut command = Command::new("go");
        command.current_dir(dir).args(args);
        for entry in env {
            let (key, value) = entry.split_once('=').unwrap();
            command.env(key, value);
        }
        let output = command.output().expect("Go toolchain is required");
        assert!(
            output.status.success(),
            "go {args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output.stdout
    }

    fn write(root: &Path, name: &str, contents: &str) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn check_build(next_gen: bool, existing_workspace: bool) {
        let temp = tempfile::tempdir().unwrap();
        // The Go host and plugin must compile identical canonical source paths.
        let root = temp.path().canonicalize().unwrap();
        let plugin = root.join("plugin/audit");
        let tidb = root.join("tidb");
        let module = "example.com/plugin-dependency";
        let version = "v1.0.0";
        let proxy = root.join("proxy");
        let module_proxy = proxy.join(module).join("@v");
        let module_file = format!("module {module}\n\ngo 1.23.0\n");
        write(&module_proxy, "v1.0.0.mod", &module_file);
        write(
            &module_proxy,
            "v1.0.0.info",
            r#"{"Version":"v1.0.0","Time":"2026-01-01T00:00:00Z"}"#,
        );
        let archive = fs::File::create(module_proxy.join("v1.0.0.zip")).unwrap();
        let mut archive = zip::ZipWriter::new(archive);
        for (name, data) in [
            ("go.mod", module_file.as_str()),
            ("dep.go", "package dep\n\nconst Value = \"published\"\n"),
        ] {
            archive
                .start_file(
                    format!("{module}@{version}/{name}"),
                    zip::write::FileOptions::default(),
                )
                .unwrap();
            std::io::Write::write_all(&mut archive, data.as_bytes()).unwrap();
        }
        archive.finish().unwrap();

        write(&root, "replacement/go.mod", &module_file);
        write(
            &root,
            "replacement/dep.go",
            "package dep\n\nconst Value = \"replacement\"\n",
        );
        write(
            &tidb,
            "go.mod",
            "module github.com/pingcap/tidb\n\ngo 1.23.0\n\nrequire example.com/plugin-dependency v1.0.0\n\nreplace example.com/plugin-dependency => ../replacement\n",
        );
        write(
            &tidb,
            "tidb.go",
            r#"package tidb

import dep "example.com/plugin-dependency"

func Value() string { return dep.Value }
"#,
        );
        write(
            &tidb,
            "pkg/plugin/plugin.go",
            r#"package plugin

const Audit = 1

type Manifest struct {
    Kind, Version                 int
    Name, Description, License    string
    BuildTime                     string
    RequireVersion                map[string]uint16
}

type AuditManifest struct { Manifest }

func ExportManifest(a *AuditManifest) *Manifest { return &a.Manifest }
"#,
        );
        write(
            &tidb,
            "loader/main.go",
            r#"package main

import (
    "fmt"
    "os"
    "plugin"

    "github.com/pingcap/tidb"
)

func main() {
    p, err := plugin.Open(os.Args[1])
    if err != nil { panic(err) }
    value, err := p.Lookup("Value")
    if err != nil { panic(err) }
    if *value.(*string) != tidb.Value() { panic("plugin and host dependencies differ") }
    fmt.Print(*value.(*string))
}
"#,
        );
        write(
            &plugin,
            "go.mod",
            "module example.com/audit\n\ngo 1.23.0\n\nrequire github.com/pingcap/tidb v0.0.0\n\nreplace github.com/pingcap/tidb => ../../tidb\n",
        );
        write(
            &plugin,
            "audit.go",
            r#"//go:build codes

package main

import "github.com/pingcap/tidb"

var Value = tidb.Value()
"#,
        );
        write(
            &plugin,
            "manifest.toml",
            &SAMPLE_MANIFEST.replace("conn_ip_example", "audit"),
        );

        let mut env = vec![
            "GOTOOLCHAIN=local".into(),
            "GOENV=off".into(),
            "GOFLAGS=-modcacherw".into(),
            "GOSUMDB=off".into(),
            "GONOPROXY=none".into(),
            "GOWORK=off".into(),
            "GO111MODULE=on".into(),
            format!("GOPROXY=file://{}", proxy.display()),
            format!("GOMODCACHE={}", root.join("modcache").display()),
        ];
        assert_eq!(go(&root, &env, &["env", "CGO_ENABLED"]), b"1\n");
        go(&plugin, &env, &["mod", "tidy"]);
        let module_files = [
            tidb.join("go.mod"),
            plugin.join("go.mod"),
            plugin.join("go.sum"),
        ];
        let original_modules = module_files.each_ref().map(|path| fs::read(path).unwrap());

        let work_file = root.join("go.work");
        let original_workspace = existing_workspace.then(|| {
            env.retain(|entry| !entry.starts_with("GOWORK="));
            env.push(format!("GOWORK={}", work_file.display()));
            go(&root, &env, &["work", "init", "tidb", "plugin/audit"]);
            fs::read(&work_file).unwrap()
        });

        let runner = FixtureRunner(env.clone());
        let mut log = Capture::new();
        let mut stdout = Capture::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_with(
                Flags {
                    pkg_dir: plugin.to_str().unwrap().into(),
                    out_dir: root.to_str().unwrap().into(),
                    next_gen,
                    ..Flags::default()
                },
                &OsFs,
                &runner,
                &FixedClock { value: "t".into() },
                &mut log,
                &mut stdout,
                "pluginpkg",
            );
        }));
        assert!(
            result.is_ok(),
            "Rust plugin packager failed: {}",
            log.string()
        );
        assert!(stdout.string().contains("success."));
        assert!(!plugin.join("audit.gen.go").exists());

        let tags = if next_gen {
            "-tags=codes,nextgen"
        } else {
            "-tags=codes"
        };
        let output = root.join("audit-1.so");
        assert_eq!(
            go(
                &tidb,
                &env,
                &["run", tags, "./loader", output.to_str().unwrap()]
            ),
            b"replacement",
        );
        for (path, original) in module_files.iter().zip(original_modules) {
            assert_eq!(fs::read(path).unwrap(), original, "modified {path:?}");
        }
        if let Some(original) = original_workspace {
            assert_eq!(fs::read(&work_file).unwrap(), original);
        }
    }

    #[test]
    fn classic() {
        check_build(false, false);
    }

    #[test]
    fn nextgen() {
        check_build(true, false);
    }

    #[test]
    fn existing_workspace() {
        check_build(false, true);
    }

    fn check_failed_packaging(runner: &ScriptedRunner) -> String {
        let fs = MemFs::new();
        let pkg = "/plugin/audit";
        fs.put(
            &format!("{pkg}/manifest.toml"),
            SAMPLE_MANIFEST.replace("conn_ip_example", "audit"),
        );
        let mut log = Capture::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_with(
                Flags {
                    pkg_dir: pkg.into(),
                    out_dir: "/out".into(),
                    ..Flags::default()
                },
                &fs,
                runner,
                &FixedClock { value: "t".into() },
                &mut log,
                &mut Capture::new(),
                "pluginpkg",
            );
        }));
        assert!(result.is_err());
        assert!(fs.get(&format!("{pkg}/audit.gen.go")).is_some());
        log.string()
    }

    #[test]
    fn downloads_tidb_and_cleans_workspace_after_failed_build() {
        let runner = ScriptedRunner::new();
        runner.outputs.borrow_mut().extend(
            [
                "off\n",
                "/plugin/audit/go.mod\n",
                "\n",
                "",
                "/cache/tidb\n",
                "",
            ]
            .map(|s| Ok(s.into())),
        );
        *runner.fail.borrow_mut() = Some(Error::exit("exit status 7"));
        assert!(check_failed_packaging(&runner).contains("exit status 7"));

        let commands = runner.commands();
        let args: Vec<_> = commands.iter().map(|cmd| cmd.args.join(" ")).collect();
        assert_eq!(
            args,
            [
                "env GOWORK",
                "env GOMOD",
                "list -m -f {{.Dir}} github.com/pingcap/tidb",
                "mod download github.com/pingcap/tidb",
                "list -m -f {{.Dir}} github.com/pingcap/tidb",
                "work init /plugin/audit /cache/tidb",
                "build -tags=codes -buildmode=plugin -o /out/audit-1.so /plugin/audit",
            ],
        );
        assert!(
            commands[..5]
                .iter()
                .all(|cmd| cmd.env == ["GO111MODULE=on"])
        );
        assert_eq!(commands[5].env, commands[6].env);
        let work_file = commands[6].env[1].strip_prefix("GOWORK=").unwrap();
        assert_eq!(Path::new(work_file).file_name().unwrap(), "go.work");
        assert!(!Path::new(work_file).parent().unwrap().exists());
    }

    #[test]
    fn rejects_package_without_go_module() {
        let runner = ScriptedRunner::new();
        runner
            .outputs
            .borrow_mut()
            .extend([Ok(String::new()), Ok("/dev/null\n".into())]);
        let log = check_failed_packaging(&runner);
        assert!(log.contains("plugin package /plugin/audit must belong to a Go module"));
        assert_eq!(runner.commands().len(), 2);
    }
}
