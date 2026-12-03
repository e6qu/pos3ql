//! kqueue backend of the reactor (macOS / BSD). Read and write interest are
//! separate filters, each carrying the registration's token.

use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::time::Duration;

use super::reactor::{Event, Interest};

pub(super) const NAME: &str = "kqueue";

pub(super) type RawEvent = libc::kevent;

pub(super) fn empty_raw_event() -> RawEvent {
    unsafe { core::mem::zeroed() }
}

pub(super) fn create() -> std::io::Result<OwnedFd> {
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // A forked child does not inherit a kqueue.
    Ok(unsafe { OwnedFd::from_raw_fd(kq) })
}

/// Adds, retokens or deletes each filter whose state differs. A failed step
/// leaves `current` describing the filters installed so far.
pub(super) fn change(
    queue: BorrowedFd<'_>,
    fd: BorrowedFd<'_>,
    current: &mut Option<Interest>,
    next: Option<Interest>,
) -> std::io::Result<()> {
    const NONE: Interest = Interest {
        token: 0,
        read: false,
        write: false,
    };
    let mut state = current.unwrap_or(NONE);
    let target = next.unwrap_or(NONE);
    for filter in [libc::EVFILT_READ, libc::EVFILT_WRITE] {
        let (installed, wanted) = if filter == libc::EVFILT_READ {
            (state.read, target.read)
        } else {
            (state.write, target.write)
        };
        let result = if wanted && (!installed || state.token != target.token) {
            control(queue, fd, filter, libc::EV_ADD, target.token)
        } else if installed && !wanted {
            control(queue, fd, filter, libc::EV_DELETE, 0)
        } else {
            Ok(())
        };
        if let Err(error) = result {
            *current = (current.is_some() || state.read || state.write).then_some(state);
            return Err(error);
        }
        if filter == libc::EVFILT_READ {
            state.read = wanted;
        } else {
            state.write = wanted;
        }
        if wanted {
            state.token = target.token;
        }
    }
    *current = next;
    Ok(())
}

fn control(
    queue: BorrowedFd<'_>,
    fd: BorrowedFd<'_>,
    filter: i16,
    flags: u16,
    token: u64,
) -> std::io::Result<()> {
    let change = libc::kevent {
        ident: fd.as_raw_fd() as libc::uintptr_t,
        filter,
        flags,
        fflags: 0,
        data: 0,
        udata: token as *mut libc::c_void,
    };
    let rc = unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            &change,
            1,
            core::ptr::null_mut(),
            0,
            core::ptr::null(),
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn wait(
    queue: BorrowedFd<'_>,
    raw: &mut [RawEvent],
    timeout: Option<Duration>,
) -> std::io::Result<usize> {
    let timespec = timeout.map(|d| libc::timespec {
        tv_sec: d.as_secs() as libc::time_t,
        tv_nsec: libc::c_long::from(d.subsec_nanos()),
    });
    let timespec_ptr = timespec
        .as_ref()
        .map_or(core::ptr::null(), |t| t as *const libc::timespec);
    let n = unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            core::ptr::null(),
            0,
            raw.as_mut_ptr(),
            raw.len() as libc::c_int,
            timespec_ptr,
        )
    };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(n as usize)
}

pub(super) fn event(raw: &RawEvent) -> Event {
    Event {
        token: raw.udata as u64,
        readable: raw.filter == libc::EVFILT_READ,
        writable: raw.filter == libc::EVFILT_WRITE,
        // kqueue reports EV_EOF alongside readability.
        eof: raw.flags & libc::EV_EOF != 0,
    }
}
