//! `agent-hibernate __pty-leader <claude|pi> [args...]`: the session leader on
//! the PTY the wrapper owns. It runs claude (or pi) in its own process group so that
//! group is not orphaned: the kernel discards a self-sent SIGTSTP in an
//! orphaned group, which would break Claude's Ctrl+Z. When claude stops, the
//! leader stops too, which the wrapper sees and turns into a real suspend.

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};

use nix::sys::signal::{SigHandler, Signal, kill, signal};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, getpid, setpgid, tcsetpgrp};

static CHILD: AtomicI32 = AtomicI32::new(0);
/// A signal that came before the child existed, passed on once it does.
static EARLY: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward(sig: libc::c_int) {
    let pid = CHILD.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe { libc::kill(pid, sig) };
    } else {
        EARLY.store(sig, Ordering::SeqCst);
    }
}

pub fn run(real: &str, args: &[String]) -> i32 {
    let stdin = unsafe { std::os::fd::BorrowedFd::borrow_raw(0) };
    unsafe {
        // tcsetpgrp from a background group would otherwise stop us.
        let _ = signal(Signal::SIGTTOU, SigHandler::SigIgn);
    }
    let mut cmd = Command::new(real);
    let arg0 = std::env::var("AGENT_HIBERNATE_ARG0").unwrap_or_else(|_| "claude".into());
    cmd.arg0(arg0).args(args).env_remove("AGENT_HIBERNATE_ARG0");
    unsafe {
        cmd.pre_exec(|| {
            setpgid(Pid::from_raw(0), Pid::from_raw(0))?;
            // Undo our SIGTTOU ignore; ignored dispositions survive exec.
            let _ = signal(Signal::SIGTTOU, SigHandler::SigDfl);
            Ok(())
        });
    }
    for sig in [Signal::SIGTERM, Signal::SIGHUP] {
        unsafe {
            let _ = signal(sig, SigHandler::Handler(forward));
        }
    }
    let child = match crate::retry::spawn(&mut cmd) {
        Ok(c) => Pid::from_raw(c.id() as i32),
        Err(e) => {
            eprintln!("agent-hibernate: starting {real}: {e}");
            return 127;
        }
    };
    CHILD.store(child.as_raw(), Ordering::SeqCst);
    let early = EARLY.swap(0, Ordering::SeqCst);
    if early > 0 {
        unsafe { libc::kill(child.as_raw(), early) };
    }
    let _ = setpgid(child, child);
    let _ = tcsetpgrp(stdin, child);
    loop {
        match waitpid(child, Some(WaitPidFlag::WUNTRACED)) {
            Ok(WaitStatus::Stopped(..)) => {
                let _ = kill(getpid(), Signal::SIGSTOP);
                // Continued by the wrapper after `fg`.
                let _ = tcsetpgrp(stdin, child);
                // The whole group: what the agent started stopped with it.
                let _ = kill(Pid::from_raw(-child.as_raw()), Signal::SIGCONT);
            }
            Ok(WaitStatus::Exited(_, code)) => return code,
            Ok(WaitStatus::Signaled(_, sig, _)) => return 128 + sig as i32,
            Err(nix::errno::Errno::EINTR) | Ok(_) => continue,
            Err(_) => return 1,
        }
    }
}
