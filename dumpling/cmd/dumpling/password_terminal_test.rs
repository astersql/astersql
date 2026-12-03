// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc. Licensed under Apache-2.0.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::{entry, password};

const TIMEOUT: Duration = Duration::from_secs(10);
const PROMPT: &[u8] = b"Enter password: ";
const CHILD_MODE: &str = "DUMPLING_PASSWORD_TEST_CHILD";

#[test]
fn test_read_password_terminal() {
    enum Input<'a> {
        Text(&'a str),
        Bytes(&'a [u8]),
        Signal(libc::c_int),
    }
    for (name, input, expected) in [
        (
            "spaces tab and unicode",
            Input::Text(" secret\t密码 \r"),
            Some(" secret\t密码 "),
        ),
        ("empty", Input::Text("\r"), Some("")),
        ("backspace", Input::Text("ab\x7fz\r"), Some("az")),
        (
            "clear line",
            Input::Text("secret\x15replacement\r"),
            Some("replacement"),
        ),
        ("Ctrl-C", Input::Text("secret\x03"), None),
        ("Ctrl-D before Enter", Input::Text("\x04\r"), Some("")),
        (
            "Ctrl-D after text",
            Input::Text("secret\x04\r"),
            Some("secret"),
        ),
        ("SIGINT", Input::Signal(libc::SIGINT), None),
        ("SIGTERM", Input::Signal(libc::SIGTERM), None),
        ("SIGHUP", Input::Signal(libc::SIGHUP), None),
        ("SIGQUIT", Input::Signal(libc::SIGQUIT), None),
        ("invalid UTF-8", Input::Bytes(b"secret\xff\r"), None),
    ] {
        let expected_error = match input {
            Input::Bytes(_) => "read password from terminal: password is not valid UTF-8",
            _ => "password prompt interrupted",
        };
        let (master, tty) = open_pty();
        let saved = terminal_state(&master);
        let child = child_command(Some(&tty))
            .env(CHILD_MODE, "read")
            .env(
                "DUMPLING_PASSWORD_TEST_EXPECTED",
                expected.unwrap_or_default(),
            )
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = TestChild::new(child, master);
        child
            .process
            .stdin
            .take()
            .unwrap()
            .write_all(b"stdin-marker")
            .unwrap();
        assert_eq!(read_pty(child.terminal(), PROMPT.len()), PROMPT, "{name}");
        wait_for_hidden_input(child.terminal());
        match input {
            Input::Text(input) => child.terminal().write_all(input.as_bytes()).unwrap(),
            Input::Bytes(input) => child.terminal().write_all(input).unwrap(),
            Input::Signal(signal) => {
                // SAFETY: This PID is the child owned by this test.
                assert_eq!(
                    unsafe { libc::kill(child.process.id() as libc::pid_t, signal) },
                    0,
                    "{name}"
                );
            }
        }
        assert_eq!(
            read_pty(child.terminal(), 2),
            b"\r\n",
            "echo leaked in {name}"
        );
        let status = child.wait();
        let mut stderr = String::new();
        child
            .process
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        if expected.is_some() {
            assert!(status.success(), "{name}: {status}: {stderr}");
        } else {
            assert_eq!(status.code(), Some(1), "{name}: {stderr}");
            assert!(stderr.contains(expected_error), "{name}: {stderr}");
            assert!(!stderr.contains("secret"), "{name}: {stderr}");
        }
        assert_eq!(saved, terminal_state(child.terminal()), "{name}");
    }
}

#[test]
fn test_password_prompt_before_version() {
    let (master, tty) = open_pty();
    let mut child = TestChild::new(
        child_command(Some(&tty))
            .env(CHILD_MODE, "cli")
            .stderr(tty.try_clone().unwrap())
            .spawn()
            .unwrap(),
        master,
    );
    assert_eq!(read_pty(child.terminal(), PROMPT.len()), PROMPT);
    wait_for_hidden_input(child.terminal());
    child.terminal().write_all(b"\r").unwrap();
    assert_eq!(read_pty(child.terminal(), 2), b"\r\n");
    // Drain the banner before waiting because the controlling terminal can
    // hold the exiting child until its output has been read.
    let banner = entry::long_version_output().replace('\n', "\r\n");
    assert_eq!(read_pty(child.terminal(), banner.len()), banner.as_bytes());
    assert_eq!(child.wait().code(), Some(1));
}

#[test]
fn test_password_cli_without_controlling_terminal() {
    for (args, code, expected) in [
        ("", 1, "--ask-password requires a controlling terminal"),
        ("--version", 0, "Release version: "),
        ("--help", 0, "--ask-password"),
    ] {
        let output = child_command(None)
            .env(CHILD_MODE, "cli-no-tty")
            .env("DUMPLING_PASSWORD_TEST_ARGS", args)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(code), "{args}: {stderr}");
        assert!(stderr.contains(expected), "{args}: {stderr}");
        assert!(!stderr.contains("Enter password: "), "{args}: {stderr}");
        if args.is_empty() {
            assert!(!stderr.contains("Release version: "), "{stderr}");
        }
    }
}

#[test]
fn test_read_password_terminal_process() {
    match std::env::var(CHILD_MODE).as_deref() {
        Ok("read") => {
            let tty = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")
                .unwrap();
            // SAFETY: tty is open and F_GETFL takes no third argument.
            let file_flags = unsafe { libc::fcntl(tty.as_raw_fd(), libc::F_GETFL) };
            assert_ne!(file_flags, -1);
            let password = match password::read_password(&tty) {
                Ok(password) => password,
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(1);
                }
            };
            // Darwin also reports kernel status bits that change on every write.
            // SAFETY: the prompt borrows tty, so it is still open.
            let restored = unsafe { libc::fcntl(tty.as_raw_fd(), libc::F_GETFL) };
            assert_ne!(restored, -1);
            assert_eq!(restored & libc::O_NONBLOCK, file_flags & libc::O_NONBLOCK);
            assert_eq!(
                password,
                std::env::var("DUMPLING_PASSWORD_TEST_EXPECTED").unwrap()
            );
            assert_eq!(io::read_to_string(io::stdin()).unwrap(), "stdin-marker");
        }
        Ok("cli") => {
            let status = entry::run_with_factory(
                vec!["--ask-password".into()],
                |config| -> astersql_dumpling_export::Result<astersql_dumpling_export::Dumper> {
                    assert!(config.Password.is_empty());
                    Err(astersql_dumpling_export::errors_new(
                        "test stops at dumper creation",
                    ))
                },
            );
            std::process::exit(status);
        }
        Ok("cli-no-tty") => {
            let mut args = vec!["--ask-password".into()];
            let extra = std::env::var("DUMPLING_PASSWORD_TEST_ARGS").unwrap();
            if !extra.is_empty() {
                args.push(extra);
            }
            std::process::exit(entry::run(args));
        }
        _ => {}
    }
}

fn child_command(tty: Option<&File>) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "password_terminal_test::test_read_password_terminal_process",
        "--nocapture",
    ]);
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    let fd = tty.map(AsRawFd::as_raw_fd);
    // SAFETY: after fork the closure uses only async-signal-safe system calls.
    // The caller keeps the slave fd open through spawn.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if let Some(fd) = fd
                && libc::ioctl(fd, libc::TIOCSCTTY as _, 0) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

struct TestChild {
    process: Child,
    master: Option<File>,
}

impl TestChild {
    fn new(process: Child, master: File) -> Self {
        Self {
            process,
            master: Some(master),
        }
    }

    fn terminal(&mut self) -> &mut File {
        self.master.as_mut().unwrap()
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "password child did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.process.kill();
        drop(self.master.take());
        let _ = self.process.wait();
    }
}

fn open_pty() -> (File, File) {
    let (mut master, mut tty) = (-1, -1);
    // SAFETY: openpty fills both fds on success. Optional output and overrides are null.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut tty,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    // SAFETY: openpty returned two owned, distinct file descriptors.
    let pair = unsafe { (File::from_raw_fd(master), File::from_raw_fd(tty)) };
    for fd in [master, tty] {
        // SAFETY: both fds are open and must stay valid until the child's pre_exec.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    pair
}

#[derive(Debug, PartialEq)]
struct TerminalState {
    input: libc::tcflag_t,
    output: libc::tcflag_t,
    control: libc::tcflag_t,
    local: libc::tcflag_t,
    #[cfg(target_os = "linux")]
    line: libc::cc_t,
    characters: [libc::cc_t; libc::NCCS],
    input_speed: libc::speed_t,
    output_speed: libc::speed_t,
}

fn terminal_state(tty: &File) -> TerminalState {
    let mut state = MaybeUninit::uninit();
    // SAFETY: tcgetattr initializes the state on success.
    assert_eq!(
        unsafe { libc::tcgetattr(tty.as_raw_fd(), state.as_mut_ptr()) },
        0
    );
    let state = unsafe { state.assume_init() };
    TerminalState {
        input: state.c_iflag,
        output: state.c_oflag,
        control: state.c_cflag,
        // BSD may set PENDIN to reprocess pending input.
        local: state.c_lflag & !libc::PENDIN,
        #[cfg(target_os = "linux")]
        line: state.c_line,
        characters: state.c_cc,
        // SAFETY: both functions read an initialized termios structure.
        input_speed: unsafe { libc::cfgetispeed(&state) },
        output_speed: unsafe { libc::cfgetospeed(&state) },
    }
}

fn wait_for_hidden_input(master: &File) {
    let deadline = Instant::now() + TIMEOUT;
    while terminal_state(master).local & libc::ECHO != 0 {
        assert!(
            Instant::now() < deadline,
            "password input must disable echo"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn read_pty(master: &mut File, len: usize) -> Vec<u8> {
    let deadline = Instant::now() + TIMEOUT;
    let mut output = vec![0; len];
    let mut read = 0;
    let mut poll = libc::pollfd {
        fd: master.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    while read < len {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // SAFETY: poll points to one initialized pollfd for the duration of the call.
        let ready = unsafe { libc::poll(&mut poll, 1, remaining.as_millis() as libc::c_int) };
        assert!(ready > 0, "waiting for terminal bytes {output:?}: {ready}");
        let count = master.read(&mut output[read..]).unwrap();
        assert!(count > 0, "password terminal closed early");
        read += count;
    }
    output
}
