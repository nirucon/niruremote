//! An eventfd that wakes a `poll` loop from another thread, and a small
//! `poll` helper. No timers are involved: a loop sleeps until a file
//! descriptor is ready or its own next deadline (if it has one).

use std::os::fd::RawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Fd(RawFd);

impl Drop for Fd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

#[derive(Clone)]
pub struct Waker {
    fd: Arc<Fd>,
}

impl Waker {
    pub fn new() -> Result<Waker, String> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(format!("eventfd: {}", std::io::Error::last_os_error()));
        }
        Ok(Waker {
            fd: Arc::new(Fd(fd)),
        })
    }

    pub fn wake(&self) {
        let one: u64 = 1;
        unsafe {
            libc::write(self.fd.0, (&one as *const u64).cast(), 8);
        }
    }

    /// Reset after waking up.
    pub fn drain(&self) {
        let mut value: u64 = 0;
        unsafe {
            libc::read(self.fd.0, (&mut value as *mut u64).cast(), 8);
        }
    }

    pub fn fd(&self) -> RawFd {
        self.fd.0
    }
}

/// Wait until one of `fds` is readable or `deadline` passes (`None`: no
/// deadline). Returns which fds are readable.
pub fn wait(fds: &[RawFd], deadline: Option<Instant>) -> Vec<bool> {
    let mut polls: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let timeout = match deadline {
        None => -1,
        Some(deadline) => {
            let left = deadline.saturating_duration_since(Instant::now());
            // Round up so we never wake a hair early and spin.
            (left + Duration::from_micros(999))
                .as_millis()
                .min(i32::MAX as u128) as i32
        }
    };
    let result = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, timeout) };
    if result <= 0 {
        return vec![false; fds.len()];
    }
    polls
        .iter()
        .map(|poll| poll.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0)
        .collect()
}

pub fn earliest(times: &[Option<Instant>]) -> Option<Instant> {
    times.iter().flatten().min().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_from_another_thread() {
        let waker = Waker::new().unwrap();
        let other = waker.clone();
        let started = Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            other.wake();
        });
        let ready = wait(&[waker.fd()], Some(Instant::now() + Duration::from_secs(5)));
        assert!(ready[0]);
        assert!(started.elapsed() < Duration::from_secs(2));
        waker.drain();
        let ready = wait(
            &[waker.fd()],
            Some(Instant::now() + Duration::from_millis(20)),
        );
        assert!(!ready[0]);
    }

    #[test]
    fn earliest_deadline() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        assert_eq!(earliest(&[None, Some(later), Some(now)]), Some(now));
        assert_eq!(earliest(&[None, None]), None);
    }
}
