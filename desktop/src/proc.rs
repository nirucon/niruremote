//! Child processes: spawning with a parent-death signal and a clean signal
//! mask, and stopping process sets without leaving anything behind.

use crate::util;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// Spawn `command` so it dies with the supervisor (`PR_SET_PDEATHSIG`), with
/// all signals unblocked (the supervisor blocks them for its signalfd), and
/// with `keep` file descriptors mapped to the given numbers.
pub fn spawn(command: &mut Command, keep: &[(i32, i32)]) -> std::io::Result<Child> {
    let keep = keep.to_vec();
    unsafe {
        command.pre_exec(move || {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGTERM as libc::c_ulong,
                0,
                0,
                0,
            );
            for (from, to) in &keep {
                if from == to {
                    let flags = libc::fcntl(*from, libc::F_GETFD);
                    libc::fcntl(*from, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                } else if libc::dup2(*from, *to) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    command.spawn()
}

/// SIGTERM the processes, wait up to `grace`, then SIGKILL what is left.
/// Returns how many needed SIGKILL.
pub fn terminate_all(pids: &[i32], grace: Duration) -> usize {
    let pids: Vec<i32> = pids.iter().copied().filter(|pid| *pid > 1).collect();
    if pids.is_empty() {
        return 0;
    }
    for pid in &pids {
        util::kill(*pid, libc::SIGTERM);
    }
    wait_gone(&pids, grace);
    let left: Vec<i32> = pids
        .iter()
        .copied()
        .filter(|pid| util::alive(*pid))
        .collect();
    for pid in &left {
        util::kill(*pid, libc::SIGKILL);
    }
    wait_gone(&left, Duration::from_secs(1));
    left.len()
}

/// Wait until none of the processes is alive, reaping our own children.
/// Short sleeps only while a stop is in progress.
pub fn wait_gone(pids: &[i32], limit: Duration) {
    let deadline = Instant::now() + limit;
    loop {
        reap_all();
        if !pids.iter().any(|pid| util::alive(*pid)) || Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Reap every exited child (we are a subreaper, so orphans come here).
/// Returns the pids that were reaped.
pub fn reap_all() -> Vec<i32> {
    let mut reaped = Vec::new();
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            return reaped;
        }
        reaped.push(pid);
    }
}

/// Run a short helper command to completion with a time limit; returns
/// (success, stdout + stderr). The command must not need input.
pub fn run_bounded(command: &mut Command, limit: Duration) -> (bool, String) {
    use std::io::Read;
    use std::process::Stdio;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match spawn(command, &[]) {
        Ok(child) => child,
        Err(error) => return (false, error.to_string()),
    };
    let pid = child.id() as i32;
    let deadline = Instant::now() + limit;
    let mut out = String::new();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stream) = stdout.as_mut() {
            let _ = stream.take(256 * 1024).read_to_string(&mut text);
        }
        if let Some(stream) = stderr.as_mut() {
            let _ = stream.take(64 * 1024).read_to_string(&mut text);
        }
        text
    });
    let status = loop {
        let mut status = 0;
        let result = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if result == pid {
            break Some(status);
        }
        if result < 0 {
            break None;
        }
        if Instant::now() >= deadline {
            util::kill(pid, libc::SIGKILL);
            unsafe { libc::waitpid(pid, &mut status, 0) };
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if let Ok(text) = reader.join() {
        out = text;
    }
    let ok = status.is_some_and(|status| libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    (ok, out)
}
