//! epoll backend of the reactor (Linux). Descriptors interested in reading
//! or writing report readiness and peer half-close.
//!
//! A closed descriptor's registration survives while a duplicate of its file
//! remains, so registrations are removed explicitly before their descriptor
//! closes; see [`super::reactor`].

use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::time::Duration;

use super::reactor::{Event, Interest};

pub(super) const NAME: &str = "epoll";

pub(super) type RawEvent = libc::epoll_event;

pub(super) fn empty_raw_event() -> RawEvent {
    libc::epoll_event { events: 0, u64: 0 }
}

pub(super) fn create() -> std::io::Result<OwnedFd> {
    let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epfd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(epfd) })
}

/// Adds, modifies or deletes the registration in one call.
pub(super) fn change(
    queue: BorrowedFd<'_>,
    fd: BorrowedFd<'_>,
    current: &mut Option<Interest>,
    next: Option<Interest>,
) -> std::io::Result<()> {
    // Linux reports hangup even with no requested events. An inactive
    // descriptor must leave the kernel queue until its owner resumes it.
    let active = |interest: &Interest| interest.read || interest.write;
    let (operation, interest) = match (current.filter(active), next.filter(active)) {
        (None, None) => {
            *current = next;
            return Ok(());
        }
        (None, Some(interest)) => (libc::EPOLL_CTL_ADD, interest),
        (Some(_), Some(interest)) => (libc::EPOLL_CTL_MOD, interest),
        (Some(interest), None) => (libc::EPOLL_CTL_DEL, interest),
    };
    let mut mask = libc::EPOLLRDHUP as u32;
    if interest.read {
        mask |= libc::EPOLLIN as u32;
    }
    if interest.write {
        mask |= libc::EPOLLOUT as u32;
    }
    let mut event = libc::epoll_event {
        events: mask,
        u64: interest.token,
    };
    let rc = unsafe { libc::epoll_ctl(queue.as_raw_fd(), operation, fd.as_raw_fd(), &mut event) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    *current = next;
    Ok(())
}

pub(super) fn wait(
    queue: BorrowedFd<'_>,
    raw: &mut [RawEvent],
    timeout: Option<Duration>,
) -> std::io::Result<usize> {
    let n = unsafe {
        libc::epoll_wait(
            queue.as_raw_fd(),
            raw.as_mut_ptr(),
            raw.len() as libc::c_int,
            wait_milliseconds(timeout),
        )
    };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(n as usize)
}

pub(super) fn event(raw: &RawEvent) -> Event {
    let events = raw.events;
    Event {
        token: raw.u64,
        readable: events & (libc::EPOLLIN as u32) != 0,
        writable: events & (libc::EPOLLOUT as u32) != 0,
        eof: events & ((libc::EPOLLHUP | libc::EPOLLRDHUP) as u32) != 0,
    }
}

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
}
