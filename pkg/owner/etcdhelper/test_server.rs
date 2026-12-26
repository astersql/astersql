// Copyright 2026 AsterSQL.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

pub struct TestEtcd {
    pub endpoint: String,
    child: Child,
}

impl TestEtcd {
    pub fn start() -> Self {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .find(|path| path.join("go.mod").is_file())
            .unwrap();
        let mut child = Command::new("go")
            .args(["run", "pkg/owner/etcdhelper/main.go"])
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let endpoint = line
            .trim()
            .strip_prefix("READY ")
            .expect("embedded etcd readiness")
            .to_owned();
        Self { endpoint, child }
    }
}

impl Drop for TestEtcd {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}
