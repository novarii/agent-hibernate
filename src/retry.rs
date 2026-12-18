//! Running the real `claude` or `pi`, tolerating their self-updates.
//!
//! Both update in place (npm reinstalls the package), and for a few seconds
//! the binary is missing, not yet executable, or busy being written. A start
//! that lands in that window should wait it out, not fail the user's turn.
//! Every spawn and exec in this crate goes through here; clippy.toml forbids
//! calling `Command::spawn` / `exec` directly so new code can't skip it.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// Longer than an npm reinstall of Claude Code (~4 s measured on ansur).
const PATIENCE: Duration = Duration::from_secs(20);
const STEP: Duration = Duration::from_millis(250);

/// Errors an in-progress install produces, rather than a real problem.
fn transient(e: &io::Error) -> bool {
    // Exact errnos: ErrorKind::NotFound also covers ENOTDIR and friends.
    matches!(e.raw_os_error(), Some(libc::ENOENT | libc::EACCES | libc::ETXTBSY))
}

/// Call `f` until it returns something, for up to [`PATIENCE`].
pub fn until_found<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if start.elapsed() >= PATIENCE {
            return None;
        }
        std::thread::sleep(STEP);
    }
}

/// Spawn, retrying while the binary looks mid-install.
pub fn spawn(cmd: &mut Command) -> io::Result<Child> {
    let start = Instant::now();
    loop {
        #[allow(clippy::disallowed_methods)]
        match cmd.spawn() {
            Err(e) if transient(&e) && start.elapsed() < PATIENCE => std::thread::sleep(STEP),
            r => return r,
        }
    }
}

/// Spawn once, for callers that must not block: they try again later on
/// their own (compaction, next tick), or the binary is this one.
pub fn spawn_now(cmd: &mut Command) -> io::Result<Child> {
    #[allow(clippy::disallowed_methods)]
    cmd.spawn()
}

/// Exec, retrying while the binary looks mid-install. Returns only on failure.
/// What it runs replaces us as the terminal's first process, so it gets the
/// terminal's resume token back.
pub fn exec(cmd: &mut Command) -> io::Error {
    if let Some(token) = crate::proto::outer_token() {
        cmd.env(crate::proto::TOKEN_ENV, token);
    }
    let start = Instant::now();
    loop {
        #[allow(clippy::disallowed_methods)]
        let e = cmd.exec();
        if !(transient(&e) && start.elapsed() < PATIENCE) {
            return e;
        }
        std::thread::sleep(STEP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn spawn_waits_for_a_binary_that_appears() {
        let dir = std::env::temp_dir().join(format!("ch-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("late");
        let writer = {
            let bin = bin.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                let tmp = bin.with_extension("tmp");
                std::fs::write(&tmp, "#!/bin/sh\nexit 7\n").unwrap();
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
                std::fs::rename(&tmp, &bin).unwrap();
            })
        };
        let status = spawn(&mut Command::new(&bin)).unwrap().wait().unwrap();
        writer.join().unwrap();
        assert_eq!(status.code(), Some(7));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_install_errors_are_transient() {
        let e = io::Error::from_raw_os_error;
        assert!(transient(&e(libc::ENOENT)) && transient(&e(libc::EACCES)) && transient(&e(libc::ETXTBSY)));
        assert!(!transient(&e(libc::ENOEXEC)) && !transient(&e(libc::ENAMETOOLONG)) && !transient(&e(libc::ENOMEM)));
    }

    #[test]
    fn until_found_retries() {
        let start = Instant::now();
        let mut n = 0;
        assert_eq!(
            until_found(|| {
                n += 1;
                (n == 3).then_some(n)
            }),
            Some(3)
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
