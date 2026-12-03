// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc. Licensed under Apache-2.0.

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;

use crate::password::read_password;

#[test]
fn test_read_password_requires_terminal() {
    let path = std::env::temp_dir().join(format!("dumpling-password-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    fs::remove_file(path).unwrap();
    file.write_all(b"PASSWORD_SECRET\n").unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let err = read_password(&file).unwrap_err();
    assert_eq!(err, "--ask-password requires a terminal");
    assert_eq!(file.stream_position().unwrap(), 0);
}
