//! Readiness reactor over epoll (Linux). Mirrors the kqueue reactor's API
//! so the server is backend-agnostic.
//!
//! Level-triggered (EPOLLIN/EPOLLOUT without EPOLLET): a condition keeps
//! firing until drained, so the server reads/writes what fits its fixed
//! buffers and is woken again for the rest. Write interest is toggled by
//! rewriting the fd's interest mask. Event buffers are sized at
//! construction; a `wait` never allocates.

#![cfg(target_os = "linux")]

use std::os::fd::RawFd;
use std::time::Duration;

use crate::mem::budget::{Budget, BudgetError};

pub struct Reactor {
    epfd: RawFd,
    raw: Box<[libc::epoll_event]>,
    events: Box<[Event]>,
    interests: Box<[Interest]>,
    ready: usize,
    max_events: usize,
}

#[derive(Clone, Copy)]
struct Interest {
    fd: RawFd,
    token: u64,
    read: bool,
    write: bool,
}

const EMPTY_INTEREST: Interest = Interest {
    fd: -1,
    token: 0,
    read: false,
    write: false,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub token: u64,
    pub readable: bool,
    pub writable: bool,
    pub eof: bool,
}

const EMPTY_EVENT: Event = Event {
    token: 0,
    readable: false,
    writable: false,
    eof: false,
};

impl Reactor {
    pub fn new(budget: &mut Budget, max_events: usize) -> Result<Self, ReactorSetupError> {
        assert!(max_events > 0, "reactor needs a non-zero event buffer");
        budget
            .draw_array(
                max_events,
                size_of::<libc::epoll_event>() + size_of::<Event>() + size_of::<Interest>(),
                "reactor_events",
            )
            .map_err(ReactorSetupError::Budget)?;
        let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epfd < 0 {
            return Err(ReactorSetupError::Os(std::io::Error::last_os_error()));
        }
        let zero = libc::epoll_event { events: 0, u64: 0 };
        Ok(Self {
            epfd,
            raw: vec![zero; max_events].into_boxed_slice(),
            events: vec![EMPTY_EVENT; max_events].into_boxed_slice(),
            interests: vec![EMPTY_INTEREST; max_events].into_boxed_slice(),
            ready: 0,
            max_events,
        })
    }

    pub const fn budget_bytes(max_events: usize) -> usize {
        max_events.saturating_mul(
            size_of::<libc::epoll_event>()
                .saturating_add(size_of::<Event>())
                .saturating_add(size_of::<Interest>()),
        )
    }

    pub fn register_read(&mut self, fd: RawFd, token: u64) -> std::io::Result<()> {
        let (index, existing) = self.interest_index(fd)?;
        let previous = self.interests[index];
        let interest = Interest {
            fd,
            token,
            read: true,
            write: existing && previous.token == token && previous.write,
        };
        let operation = if existing {
            libc::EPOLL_CTL_MOD
        } else {
            libc::EPOLL_CTL_ADD
        };
        let result = match self.ctl(operation, interest) {
            // close/dup2 removes the kernel registration while the fixed slot
            // still remembers the descriptor. Register its current owner anew.
            Err(error) if existing && error.raw_os_error() == Some(libc::ENOENT) => {
                self.ctl(libc::EPOLL_CTL_ADD, interest)
            }
            result => result,
        };
        match result {
            Ok(()) => {
                self.interests[index] = interest;
                Ok(())
            }
            Err(error) => {
                self.interests[index] = if existing { previous } else { EMPTY_INTEREST };
                Err(error)
            }
        }
    }

    pub fn register_read_oneshot(&mut self, fd: RawFd, token: u64) -> std::io::Result<()> {
        self.register_read(fd, token)
    }

    pub fn set_read_interest(
        &mut self,
        fd: RawFd,
        token: u64,
        enabled: bool,
    ) -> std::io::Result<()> {
        let index = self.existing_interest_index(fd)?;
        self.interests[index].token = token;
        self.interests[index].read = enabled;
        self.ctl(libc::EPOLL_CTL_MOD, self.interests[index])
    }

    /// Level-triggered read plus optional write interest.
    pub fn set_write_interest(
        &mut self,
        fd: RawFd,
        token: u64,
        enabled: bool,
    ) -> std::io::Result<()> {
        let index = self.existing_interest_index(fd)?;
        self.interests[index].token = token;
        self.interests[index].write = enabled;
        self.ctl(libc::EPOLL_CTL_MOD, self.interests[index])
    }

    /// A closed request may retain an integer already reused by another owner.
    pub fn deregister_owned(&mut self, fd: RawFd, token: u64) -> std::io::Result<()> {
        if self
            .interests
            .iter()
            .any(|interest| interest.fd == fd && interest.token == token)
        {
            self.deregister(fd)?;
        }
        Ok(())
    }

    pub fn deregister(&mut self, fd: RawFd) -> std::io::Result<()> {
        let mut ev = libc::epoll_event { events: 0, u64: 0 };
        let rc = unsafe { libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_DEL, fd, &mut ev) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            // Closing the fd already removed it. Its number may be free
            // (EBADF), name an unregistered descriptor (ENOENT), or name one
            // epoll cannot watch at all, such as a regular file (EPERM).
            if !matches!(
                err.raw_os_error(),
                Some(libc::ENOENT) | Some(libc::EBADF) | Some(libc::EPERM)
            ) {
                return Err(err);
            }
        }
        if let Some(interest) = self.interests.iter_mut().find(|interest| interest.fd == fd) {
            *interest = EMPTY_INTEREST;
        }
        Ok(())
    }

    pub fn poll(&mut self, timeout: Option<Duration>) -> std::io::Result<usize> {
        self.wait(timeout).map(<[Event]>::len)
    }

    pub fn event(&self, i: usize) -> Event {
        assert!(i < self.ready, "event index out of range");
        self.events[i]
    }

    pub fn wait(&mut self, timeout: Option<Duration>) -> std::io::Result<&[Event]> {
        let n = unsafe {
            libc::epoll_wait(
                self.epfd,
                self.raw.as_mut_ptr(),
                self.max_events as libc::c_int,
                wait_milliseconds(timeout),
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                self.ready = 0;
                return Ok(&self.events[..0]);
            }
            return Err(err);
        }
        self.ready = n as usize;
        for i in 0..self.ready {
            let raw = &self.raw[i];
            let e = raw.events;
            self.events[i] = Event {
                token: raw.u64,
                readable: e & (libc::EPOLLIN as u32) != 0,
                writable: e & (libc::EPOLLOUT as u32) != 0,
                eof: e & ((libc::EPOLLHUP | libc::EPOLLRDHUP) as u32) != 0,
            };
        }
        Ok(&self.events[..self.ready])
    }

    fn interest_index(&mut self, fd: RawFd) -> std::io::Result<(usize, bool)> {
        if let Some(index) = self.interests.iter().position(|interest| interest.fd == fd) {
            return Ok((index, true));
        }
        let Some(index) = self.interests.iter().position(|interest| interest.fd == -1) else {
            return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
        };
        self.interests[index].fd = fd;
        Ok((index, false))
    }

    fn existing_interest_index(&self, fd: RawFd) -> std::io::Result<usize> {
        self.interests
            .iter()
            .position(|interest| interest.fd == fd)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))
    }

    fn ctl(&self, op: libc::c_int, interest: Interest) -> std::io::Result<()> {
        let mut mask = 0u32;
        if interest.read {
            mask |= libc::EPOLLIN as u32;
        }
        if interest.write {
            mask |= libc::EPOLLOUT as u32;
        }
        // Watch for peer half-close alongside read interest.
        let mut ev = libc::epoll_event {
            events: mask | (libc::EPOLLRDHUP as u32),
            u64: interest.token,
        };
        let rc = unsafe { libc::epoll_ctl(self.epfd, op, interest.fd, &mut ev) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        unsafe { libc::close(self.epfd) };
    }
}

#[derive(Debug)]
pub enum ReactorSetupError {
    Budget(BudgetError),
    Os(std::io::Error),
}

impl std::fmt::Display for ReactorSetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget(e) => write!(f, "reactor: {e}"),
            Self::Os(e) => write!(f, "reactor: epoll setup failed: {e}"),
        }
    }
}

impl std::error::Error for ReactorSetupError {}

/// epoll waits in whole milliseconds. Rounding a deadline up keeps a
/// sub-millisecond wait from becoming a zero-timeout busy turn; only an
/// explicit zero polls.
fn wait_milliseconds(timeout: Option<Duration>) -> libc::c_int {
    timeout.map_or(-1, |duration| {
        duration
            .as_nanos()
            .div_ceil(1_000_000)
            .min(libc::c_int::MAX as u128) as libc::c_int
    })
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn wait_timeout_rounds_partial_milliseconds_up() {
        assert_eq!(wait_milliseconds(None), -1);
        assert_eq!(wait_milliseconds(Some(Duration::ZERO)), 0);
        assert_eq!(wait_milliseconds(Some(Duration::from_nanos(1))), 1);
        assert_eq!(wait_milliseconds(Some(Duration::from_micros(999))), 1);
        assert_eq!(wait_milliseconds(Some(Duration::from_millis(2))), 2);
        assert_eq!(wait_milliseconds(Some(Duration::from_micros(2_001))), 3);
        assert_eq!(
            wait_milliseconds(Some(Duration::from_secs(u64::MAX))),
            libc::c_int::MAX
        );
    }

    /// A request closes its socket before the reactor drops the
    /// registration, and the number can then name a regular file, which
    /// epoll refuses with EPERM. Dropping the stale registration succeeds.
    #[test]
    fn stale_registration_drops_after_its_number_names_a_file() {
        let mut budget = Budget::new(1 << 20);
        let mut reactor = Reactor::new(&mut budget, 4).unwrap();
        let (peer, watched) = UnixStream::pair().unwrap();
        let fd = std::os::fd::IntoRawFd::into_raw_fd(watched);
        reactor.register_read(fd, 7).unwrap();
        let path = std::env::temp_dir().join(format!("pos3ql-epoll-{}", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        // The socket closes and its number names the file in one step, as
        // when another owner reuses the number.
        assert_eq!(unsafe { libc::dup2(file.as_raw_fd(), fd) }, fd);
        reactor.deregister_owned(fd, 7).unwrap();
        assert!(reactor.existing_interest_index(fd).is_err());
        assert_eq!(unsafe { libc::close(fd) }, 0);
        drop(file);
        drop(peer);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn write_interest_preserves_disabled_read_interest() {
        let mut budget = Budget::new(1 << 20);
        let mut reactor = Reactor::new(&mut budget, 4).unwrap();
        let (mut peer, watched) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        watched.set_nonblocking(true).unwrap();

        reactor.register_read(watched.as_raw_fd(), 9).unwrap();
        reactor
            .set_read_interest(watched.as_raw_fd(), 9, false)
            .unwrap();
        peer.write_all(b"parked request").unwrap();
        reactor
            .set_write_interest(watched.as_raw_fd(), 9, true)
            .unwrap();

        let events = reactor.wait(Some(Duration::from_millis(1000))).unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.token == 9 && event.writable)
        );
        assert!(
            !events
                .iter()
                .any(|event| event.token == 9 && event.readable)
        );
    }
}
