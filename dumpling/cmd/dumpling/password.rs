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

const CONTROLLING_TERMINAL_REQUIRED: &str = "--ask-password requires a controlling terminal";

#[cfg(unix)]
pub(crate) use unix::prompt_for_password;
#[cfg(all(test, unix))]
pub(crate) use unix::read_password;

#[cfg(not(unix))]
pub(crate) fn prompt_for_password() -> Result<String, String> {
    Err(CONTROLLING_TERMINAL_REQUIRED.into())
}

#[cfg(unix)]
mod unix {
    use std::fs::{File, OpenOptions};
    use std::io::{self, IsTerminal, Read, Write};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, RawFd};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use zeroize::{Zeroize, Zeroizing};

    const PROMPT: &str = "Enter password: ";
    const INTERRUPTED: &str = "password prompt interrupted";
    const SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];
    // sigaction installs process-wide dispositions, so only one prompt may own them.
    static PROMPT_LOCK: Mutex<()> = Mutex::new(());
    static INTERRUPTED_PROMPT: AtomicBool = AtomicBool::new(false);

    pub(crate) fn prompt_for_password() -> Result<String, String> {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|_| super::CONTROLLING_TERMINAL_REQUIRED.to_owned())?;
        read_password(&tty)
    }

    pub(crate) fn read_password(mut tty: &File) -> Result<String, String> {
        if !tty.is_terminal() {
            return Err("--ask-password requires a terminal".into());
        }
        let _prompt = PROMPT_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fd = tty.as_raw_fd();
        let saved = terminal_state(fd).map_err(|err| format!("save password terminal: {err}"))?;
        // SAFETY: fd is an open terminal and F_GETFL takes no third argument.
        let saved_file_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if saved_file_flags == -1 {
            return Err(format!(
                "save password terminal: {}",
                io::Error::last_os_error()
            ));
        }
        let _signals = PromptSignals::install()
            .map_err(|err| format!("watch password terminal signals: {err}"))?;
        let mut terminal = PasswordTerminal {
            fd,
            saved,
            saved_file_flags,
            changed: false,
        };
        let password = (|| {
            tty.write_all(PROMPT.as_bytes())
                .map_err(|err| format!("write password prompt: {err}"))?;
            terminal.hide_input().map_err(read_error)?;
            read_line(tty)
        })();

        let restored = terminal.restore();
        let _ = writeln!(tty);
        if INTERRUPTED_PROMPT.load(Ordering::Relaxed) {
            if let Err(err) = restored {
                let _ = writeln!(io::stderr(), "restore password terminal: {err}");
            }
            return Err(INTERRUPTED.into());
        }
        restored.map_err(|err| format!("restore password terminal: {err}"))?;
        std::str::from_utf8(&password?)
            .map(str::to_owned)
            .map_err(|_| "read password from terminal: password is not valid UTF-8".into())
    }

    fn read_error(err: io::Error) -> String {
        format!("read password from terminal: {err}")
    }

    fn read_line(mut tty: &File) -> Result<Zeroizing<Vec<u8>>, String> {
        let mut bytes = Zeroizing::new(Vec::new());
        let mut byte = Zeroizing::new([0u8]);
        while !INTERRUPTED_PROMPT.load(Ordering::Relaxed) {
            let waiting = match tty.read(&mut *byte) {
                // In canonical mode Ctrl-D can produce a zero-byte read while the
                // terminal stays open. Continue reading until Enter.
                Ok(0) => true,
                Ok(_) => false,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => true,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(read_error(err)),
            };
            if waiting {
                // Darwin's /dev/tty rejects poll. Nonblocking reads also let us
                // observe a signal delivered to another thread.
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            match byte[0] {
                b'\n' => return Ok(bytes),
                b'\r' => {}
                b'\x08' => {
                    if let Some(last) = bytes.last_mut() {
                        last.zeroize();
                        bytes.pop();
                    }
                }
                value => bytes.push(value),
            }
        }
        Err(INTERRUPTED.into())
    }

    fn terminal_state(fd: RawFd) -> io::Result<libc::termios> {
        let mut state = MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes state when it succeeds.
        if unsafe { libc::tcgetattr(fd, state.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { state.assume_init() })
    }

    fn set_terminal_state(fd: RawFd, state: &libc::termios) -> io::Result<()> {
        loop {
            // SAFETY: state is an initialized termios and fd is held by the caller.
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, state) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    struct PasswordTerminal {
        fd: RawFd,
        saved: libc::termios,
        saved_file_flags: libc::c_int,
        changed: bool,
    }

    impl PasswordTerminal {
        fn hide_input(&mut self) -> io::Result<()> {
            let mut state = self.saved;
            state.c_lflag &= !libc::ECHO;
            state.c_lflag |= libc::ICANON | libc::ISIG;
            state.c_iflag |= libc::ICRNL;
            self.changed = true;
            self.set_file_flags(self.saved_file_flags | libc::O_NONBLOCK)?;
            set_terminal_state(self.fd, &state)
        }

        fn set_file_flags(&self, flags: libc::c_int) -> io::Result<()> {
            // SAFETY: fd stays open throughout the prompt and F_SETFL takes an int.
            if unsafe { libc::fcntl(self.fd, libc::F_SETFL, flags) } == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn restore(&mut self) -> io::Result<()> {
            if self.changed {
                let attributes = set_terminal_state(self.fd, &self.saved);
                let file_flags = self.set_file_flags(self.saved_file_flags);
                attributes.and(file_flags)?;
                self.changed = false;
            }
            Ok(())
        }
    }

    impl Drop for PasswordTerminal {
        fn drop(&mut self) {
            let _ = self.restore();
        }
    }

    extern "C" fn interrupt_prompt(_: libc::c_int) {
        INTERRUPTED_PROMPT.store(true, Ordering::Relaxed);
    }

    struct PromptSignals(Vec<(libc::c_int, libc::sigaction)>);

    impl PromptSignals {
        fn install() -> io::Result<Self> {
            INTERRUPTED_PROMPT.store(false, Ordering::Relaxed);
            let mut previous = Self(Vec::with_capacity(SIGNALS.len()));
            // SAFETY: zero is a valid initial sigaction representation. Explicitly
            // initialize the signal mask and install a C ABI handler.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = interrupt_prompt as *const () as libc::sighandler_t;
            unsafe { libc::sigemptyset(&mut action.sa_mask) };
            for signal in SIGNALS {
                let mut old = MaybeUninit::uninit();
                // SAFETY: action is initialized and sigaction fills old on success.
                if unsafe { libc::sigaction(signal, &action, old.as_mut_ptr()) } == -1 {
                    return Err(io::Error::last_os_error());
                }
                previous.0.push((signal, unsafe { old.assume_init() }));
            }
            Ok(previous)
        }
    }

    impl Drop for PromptSignals {
        fn drop(&mut self) {
            for (signal, old) in self.0.iter().rev() {
                // SAFETY: old is the disposition saved by the successful install.
                unsafe { libc::sigaction(*signal, old, std::ptr::null_mut()) };
            }
        }
    }
}
