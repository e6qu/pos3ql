//! Readiness reactor over one kernel queue: kqueue on macOS/BSD, epoll on
//! Linux.
//!
//! Level-triggered: a condition keeps firing until drained, so the server
//! reads or writes what fits its fixed buffers and is woken again for the
//! rest. Event buffers are sized at construction; a wait never allocates.
//!
//! Every queue operation names its descriptor through a [`BorrowedFd`], so
//! the caller holds the descriptor open while the kernel acts on it. Once a
//! descriptor closes, its number can name another owner's file at once (a
//! client socket, an object-store socket, a file a SQL worker opened), so no
//! registration is ever removed by number afterwards:
//!
//! - The server deregisters the descriptors it owns (listeners, client and
//!   subscription sockets) before it closes them.
//! - A descriptor that another owner may close, on any thread (an
//!   object-store request's socket), is a [`Watched`]: its registration is
//!   removed when it drops, while the descriptor is still open.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "linux")]
use super::epoll as backend;
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
use super::kqueue as backend;
use crate::mem::budget::{Budget, BudgetError};

/// What a registered descriptor reports, and the caller-chosen token (for
/// example a connection slot) its events carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interest {
    pub(crate) token: u64,
    pub(crate) read: bool,
    pub(crate) write: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    /// Token of the registration that reported.
    pub token: u64,
    pub readable: bool,
    pub writable: bool,
    /// The peer closed its end.
    pub eof: bool,
}

const EMPTY_EVENT: Event = Event {
    token: 0,
    readable: false,
    writable: false,
    eof: false,
};

/// A shared handle to the reactor's kernel queue. The queue stays open while
/// any handle does, so a [`Watched`] descriptor can always remove its own
/// registration.
#[derive(Clone)]
pub(crate) struct ReadinessQueue(Arc<Queue>);

struct Queue {
    fd: OwnedFd,
    /// Registration changes made, so tests can prove a path made none.
    #[cfg(test)]
    changes: std::sync::atomic::AtomicUsize,
}

impl ReadinessQueue {
    fn new(fd: OwnedFd) -> Self {
        Self(Arc::new(Queue {
            fd,
            #[cfg(test)]
            changes: std::sync::atomic::AtomicUsize::new(0),
        }))
    }

    /// Moves `fd`'s registration from `current` to `next`. On failure
    /// `current` still describes what the kernel holds.
    fn change(
        &self,
        fd: BorrowedFd<'_>,
        current: &mut Option<Interest>,
        next: Option<Interest>,
    ) -> std::io::Result<()> {
        if *current == next {
            return Ok(());
        }
        #[cfg(test)]
        self.0
            .changes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        backend::change(self.0.fd.as_fd(), fd, current, next)
    }

    #[cfg(test)]
    pub(crate) fn changes(&self) -> usize {
        self.0.changes.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// A descriptor and its readiness registration, owned together. Dropping a
/// `Watched` removes the registration while the descriptor is still open and
/// only then closes it, so an owner that closes its descriptor on any thread
/// never leaves a registration to be removed by a number already reused.
pub(crate) struct Watched<D: AsFd> {
    /// Set while `interest` holds a registration on this queue.
    queue: Option<ReadinessQueue>,
    interest: Option<Interest>,
    descriptor: D,
}

impl<D: AsFd> Watched<D> {
    pub(crate) fn new(descriptor: D) -> Self {
        Self {
            queue: None,
            interest: None,
            descriptor,
        }
    }

    /// Registers the descriptor on `queue`, or updates its interest. A
    /// descriptor is watched by one queue at a time.
    pub(crate) fn watch(
        &mut self,
        queue: &ReadinessQueue,
        interest: Interest,
    ) -> std::io::Result<()> {
        if let Some(registered) = &self.queue {
            assert!(
                Arc::ptr_eq(&registered.0, &queue.0),
                "a watched descriptor belongs to one readiness queue"
            );
        }
        let result = queue.change(self.descriptor.as_fd(), &mut self.interest, Some(interest));
        match (self.interest, &self.queue) {
            (Some(_), None) => self.queue = Some(queue.clone()),
            (None, Some(_)) => self.queue = None,
            _ => {}
        }
        result
    }

    /// Removes the registration, keeping the descriptor open.
    pub(crate) fn unwatch(&mut self) -> std::io::Result<()> {
        let Some(queue) = self.queue.take() else {
            return Ok(());
        };
        let result = queue.change(self.descriptor.as_fd(), &mut self.interest, None);
        if self.interest.is_some() {
            self.queue = Some(queue);
        }
        result
    }
}

impl<D: AsFd> std::ops::Deref for Watched<D> {
    type Target = D;

    fn deref(&self) -> &D {
        &self.descriptor
    }
}

impl<D: AsFd> std::ops::DerefMut for Watched<D> {
    fn deref_mut(&mut self) -> &mut D {
        &mut self.descriptor
    }
}

impl<D: AsFd> Drop for Watched<D> {
    fn drop(&mut self) {
        // The descriptor closes after this returns. Removing the
        // registration of a descriptor this value still holds open can only
        // fail if the kernel and this record disagree.
        if let Err(error) = self.unwatch() {
            panic!("watched descriptor registration removal failed: {error}");
        }
    }
}

pub struct Reactor {
    queue: ReadinessQueue,
    raw: Box<[backend::RawEvent]>,
    events: Box<[Event]>,
    ready: usize,
    /// Registrations of the descriptors the server itself owns and closes.
    registrations: Box<[Registration]>,
}

#[derive(Clone, Copy)]
struct Registration {
    fd: RawFd,
    interest: Option<Interest>,
}

const FREE_REGISTRATION: Registration = Registration {
    fd: -1,
    interest: None,
};

impl Reactor {
    pub fn new(budget: &mut Budget, max_events: usize) -> Result<Self, ReactorSetupError> {
        assert!(max_events > 0, "reactor needs a non-zero event buffer");
        budget
            .draw_array(
                max_events,
                size_of::<backend::RawEvent>() + size_of::<Event>() + size_of::<Registration>(),
                "reactor_events",
            )
            .map_err(ReactorSetupError::Budget)?;
        let queue = backend::create().map_err(ReactorSetupError::Os)?;
        Ok(Self {
            queue: ReadinessQueue::new(queue),
            raw: vec![backend::empty_raw_event(); max_events].into_boxed_slice(),
            events: vec![EMPTY_EVENT; max_events].into_boxed_slice(),
            ready: 0,
            registrations: vec![FREE_REGISTRATION; max_events].into_boxed_slice(),
        })
    }

    /// Bytes `new` will draw from the budget for a given event capacity.
    pub const fn budget_bytes(max_events: usize) -> usize {
        max_events.saturating_mul(
            size_of::<backend::RawEvent>()
                .saturating_add(size_of::<Event>())
                .saturating_add(size_of::<Registration>()),
        )
    }

    /// The queue that [`Watched`] descriptors register on.
    pub(crate) fn queue(&self) -> &ReadinessQueue {
        &self.queue
    }

    /// Registers level-triggered read interest for `fd`, reported with
    /// `token`. Write interest survives only for the same token.
    pub fn register_read(&mut self, fd: BorrowedFd<'_>, token: u64) -> std::io::Result<()> {
        let index = match self.index(fd) {
            Some(index) => index,
            None => self
                .registrations
                .iter()
                .position(|registration| registration.fd == -1)
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOSPC))?,
        };
        let write = self.registrations[index]
            .interest
            .is_some_and(|interest| interest.token == token && interest.write);
        self.change(
            index,
            fd,
            Interest {
                token,
                read: true,
                write,
            },
        )
    }

    /// Sets read-readiness reporting for a registered `fd`.
    pub fn set_read_interest(
        &mut self,
        fd: BorrowedFd<'_>,
        token: u64,
        enabled: bool,
    ) -> std::io::Result<()> {
        let (index, interest) = self.registered(fd)?;
        self.change(
            index,
            fd,
            Interest {
                token,
                read: enabled,
                ..interest
            },
        )
    }

    /// Sets write-readiness reporting for a registered `fd`; setting the
    /// state it already has changes nothing.
    pub fn set_write_interest(
        &mut self,
        fd: BorrowedFd<'_>,
        token: u64,
        enabled: bool,
    ) -> std::io::Result<()> {
        let (index, interest) = self.registered(fd)?;
        self.change(
            index,
            fd,
            Interest {
                token,
                write: enabled,
                ..interest
            },
        )
    }

    /// Removes `fd`'s registration. Call it before closing `fd`.
    pub fn deregister(&mut self, fd: BorrowedFd<'_>) -> std::io::Result<()> {
        let (index, interest) = self.registered(fd)?;
        let mut current = Some(interest);
        let result = self.queue.change(fd, &mut current, None);
        self.record(index, fd, current);
        result
    }

    fn change(&mut self, index: usize, fd: BorrowedFd<'_>, next: Interest) -> std::io::Result<()> {
        let mut current = self.registrations[index].interest;
        let result = self.queue.change(fd, &mut current, Some(next));
        self.record(index, fd, current);
        result
    }

    fn record(&mut self, index: usize, fd: BorrowedFd<'_>, interest: Option<Interest>) {
        self.registrations[index] = match interest {
            Some(_) => Registration {
                fd: fd.as_raw_fd(),
                interest,
            },
            None => FREE_REGISTRATION,
        };
    }

    fn index(&self, fd: BorrowedFd<'_>) -> Option<usize> {
        self.registrations
            .iter()
            .position(|registration| registration.fd == fd.as_raw_fd())
    }

    fn registered(&self, fd: BorrowedFd<'_>) -> std::io::Result<(usize, Interest)> {
        self.index(fd)
            .and_then(|index| Some((index, self.registrations[index].interest?)))
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))
    }

    /// Like [`Self::wait`], but returns only the count; events are fetched
    /// with [`Self::event`]. Lets callers mutate other state while walking
    /// the events without holding a borrow of the reactor.
    pub fn poll(&mut self, timeout: Option<Duration>) -> std::io::Result<usize> {
        self.wait(timeout).map(<[Event]>::len)
    }

    pub fn event(&self, i: usize) -> Event {
        assert!(i < self.ready, "event index out of range");
        self.events[i]
    }

    /// Blocks until at least one event or the timeout elapses; `None` waits
    /// indefinitely. An interrupted wait returns no events.
    pub fn wait(&mut self, timeout: Option<Duration>) -> std::io::Result<&[Event]> {
        self.ready = 0;
        let ready = match backend::wait(self.queue.0.fd.as_fd(), &mut self.raw, timeout) {
            Ok(ready) => ready,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => 0,
            Err(error) => return Err(error),
        };
        for (event, raw) in self.events.iter_mut().zip(&self.raw[..ready]) {
            *event = backend::event(raw);
        }
        self.ready = ready;
        Ok(&self.events[..ready])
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
            Self::Os(e) => write!(f, "reactor: {} setup failed: {e}", backend::NAME),
        }
    }
}

impl std::error::Error for ReactorSetupError {}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::{FromRawFd, IntoRawFd};
    use std::os::unix::net::UnixStream;

    fn pair() -> (UnixStream, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();
        (a, b)
    }

    fn reactor(events: usize) -> Reactor {
        let mut budget = Budget::new(Reactor::budget_bytes(events));
        Reactor::new(&mut budget, events).unwrap()
    }

    /// A descriptor number no other test thread receives while this test
    /// holds or reuses it: threads take the lowest free number, and this one
    /// sits just below the descriptor limit.
    fn private_number(source: &UnixStream) -> RawFd {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let base = limit.rlim_cur.min(4096) as RawFd - 16;
        let number = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_DUPFD_CLOEXEC, base) };
        assert!(number >= base, "{}", std::io::Error::last_os_error());
        number
    }

    /// Moves `stream` to the lowest free number at or above `number`.
    fn renumber(stream: UnixStream, number: RawFd) -> UnixStream {
        let moved = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_DUPFD_CLOEXEC, number) };
        assert!(moved >= 0, "{}", std::io::Error::last_os_error());
        unsafe { UnixStream::from_raw_fd(moved) }
    }

    #[test]
    fn read_readiness_with_token_and_eof() {
        let mut reactor = reactor(16);
        let (mut a, b) = pair();

        reactor.register_read(b.as_fd(), 7).unwrap();
        assert!(
            reactor
                .wait(Some(Duration::from_millis(1)))
                .unwrap()
                .is_empty()
        );

        a.write_all(b"hi").unwrap();
        let events = reactor.wait(Some(Duration::from_millis(1000))).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].token, 7);
        assert!(events[0].readable);
        assert!(!events[0].eof);

        // Level-triggered: still ready until drained.
        let events = reactor.wait(Some(Duration::from_millis(1000))).unwrap();
        assert_eq!(events.len(), 1);
        let mut buffer = [0u8; 8];
        let mut b_reader = &b;
        assert_eq!(b_reader.read(&mut buffer).unwrap(), 2);

        drop(a);
        let events = reactor.wait(Some(Duration::from_millis(1000))).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].eof, "peer close must surface as EOF");
        reactor.deregister(b.as_fd()).unwrap();
    }

    #[test]
    fn write_interest_toggles() {
        let mut reactor = reactor(16);
        let (a, _b) = pair();
        reactor.register_read(a.as_fd(), 3).unwrap();

        // Disabling what is not enabled changes nothing.
        let changes = reactor.queue().changes();
        reactor.set_write_interest(a.as_fd(), 3, false).unwrap();
        assert_eq!(reactor.queue().changes(), changes);

        reactor.set_write_interest(a.as_fd(), 3, true).unwrap();
        let events = reactor.wait(Some(Duration::from_millis(1000))).unwrap();
        assert!(events.iter().any(|e| e.token == 3 && e.writable));

        reactor.set_write_interest(a.as_fd(), 3, false).unwrap();
        assert!(
            reactor
                .wait(Some(Duration::from_millis(1)))
                .unwrap()
                .is_empty()
        );
        reactor.deregister(a.as_fd()).unwrap();
    }

    #[test]
    fn read_interest_toggles() {
        let mut reactor = reactor(16);
        let (mut a, b) = pair();

        reactor.register_read(b.as_fd(), 4).unwrap();
        reactor.set_read_interest(b.as_fd(), 4, false).unwrap();
        a.write_all(b"x").unwrap();
        assert!(
            reactor
                .wait(Some(Duration::from_millis(1)))
                .unwrap()
                .is_empty()
        );
        reactor.set_read_interest(b.as_fd(), 4, true).unwrap();
        assert!(
            reactor
                .wait(Some(Duration::from_millis(1000)))
                .unwrap()
                .iter()
                .any(|event| event.token == 4 && event.readable)
        );
        reactor.deregister(b.as_fd()).unwrap();
    }

    #[test]
    fn disabled_socket_stays_quiet_even_when_its_peer_closes() {
        let mut reactor = reactor(4);
        let (peer, watched) = pair();
        reactor.register_read(watched.as_fd(), 9).unwrap();
        reactor
            .set_read_interest(watched.as_fd(), 9, false)
            .unwrap();
        drop(peer);
        assert!(reactor.wait(Some(Duration::ZERO)).unwrap().is_empty());
        reactor.set_read_interest(watched.as_fd(), 9, true).unwrap();
        assert!(
            reactor
                .wait(Some(Duration::from_secs(1)))
                .unwrap()
                .iter()
                .any(|event| event.token == 9 && event.readable && event.eof)
        );
        reactor.deregister(watched.as_fd()).unwrap();
    }

    #[test]
    fn write_interest_preserves_disabled_read_interest() {
        let mut reactor = reactor(4);
        let (mut peer, watched) = pair();

        reactor.register_read(watched.as_fd(), 9).unwrap();
        reactor
            .set_read_interest(watched.as_fd(), 9, false)
            .unwrap();
        peer.write_all(b"parked request").unwrap();
        reactor
            .set_write_interest(watched.as_fd(), 9, true)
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
        reactor.deregister(watched.as_fd()).unwrap();
    }

    #[test]
    fn deregister_stops_events() {
        let mut reactor = reactor(16);
        let (mut a, b) = pair();
        reactor.register_read(b.as_fd(), 1).unwrap();
        a.write_all(b"x").unwrap();
        assert_eq!(
            reactor
                .wait(Some(Duration::from_millis(1000)))
                .unwrap()
                .len(),
            1
        );
        reactor.deregister(b.as_fd()).unwrap();
        assert!(
            reactor
                .wait(Some(Duration::from_millis(1)))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn wait_does_not_allocate() {
        let mut reactor = reactor(16);
        let (mut a, b) = pair();
        reactor.register_read(b.as_fd(), 9).unwrap();
        a.write_all(b"payload").unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let events = reactor.wait(Some(Duration::from_millis(1000))).unwrap();
            assert_eq!(events.len(), 1);
        });
        reactor.deregister(b.as_fd()).unwrap();
    }

    /// An owner closes its watched socket and another file takes the number
    /// at once. The registration left before the socket closed: the new
    /// file's registration and events stay intact, and nothing afterwards
    /// touches the number. A duplicate keeps the old socket's file open, so
    /// on epoll only an explicit removal can silence it.
    #[test]
    fn watched_descriptor_leaves_its_reused_number_to_the_new_owner() {
        let mut reactor = reactor(4);
        let queue = reactor.queue().clone();
        let (mut old_peer, old) = pair();
        let number = private_number(&old);
        drop(old);
        let old = unsafe { UnixStream::from_raw_fd(number) };
        let duplicate = old.try_clone().unwrap();
        let mut watched = Watched::new(old);
        watched
            .watch(
                &queue,
                Interest {
                    token: 11,
                    read: true,
                    write: true,
                },
            )
            .unwrap();
        old_peer.write_all(b"old owner").unwrap();
        assert!(
            reactor
                .wait(Some(Duration::from_secs(1)))
                .unwrap()
                .iter()
                .any(|event| event.token == 11)
        );

        let changes = queue.changes();
        drop(watched);
        assert_eq!(queue.changes(), changes + 1, "the drop removes the watch");
        let (mut new_peer, new) = pair();
        let new = renumber(new, number);
        assert_eq!(new.as_raw_fd(), number, "the new file takes the number");
        reactor.register_read(new.as_fd(), 22).unwrap();
        let changes = queue.changes();
        crate::mem::guard::forbid_alloc(|| {
            assert!(reactor.wait(Some(Duration::ZERO)).unwrap().is_empty());
            new_peer.write_all(b"new owner").unwrap();
            let events = reactor.wait(Some(Duration::from_secs(1))).unwrap();
            assert!(!events.is_empty());
            assert!(events.iter().all(|event| event.token == 22));
            assert!(events.iter().any(|event| event.readable));
        });
        assert_eq!(queue.changes(), changes);
        reactor.deregister(new.as_fd()).unwrap();
        assert!(reactor.wait(Some(Duration::ZERO)).unwrap().is_empty());
        drop(duplicate);
    }

    /// Removing a registration the caller does not hold is an error, not a
    /// silent success: neither a number never registered nor one whose
    /// registered file was replaced.
    #[test]
    fn deregister_reports_a_registration_the_caller_does_not_hold() {
        let mut reactor = reactor(4);
        let (_peer, unregistered) = pair();
        let error = reactor.deregister(unregistered.as_fd()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOENT));

        let (_old_peer, registered) = pair();
        reactor.register_read(registered.as_fd(), 7).unwrap();
        let path = std::env::temp_dir().join(format!("pos3ql-reactor-{}", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        // A buggy owner lets a regular file replace its registered socket.
        let number = registered.into_raw_fd();
        assert_eq!(unsafe { libc::dup2(file.as_raw_fd(), number) }, number);
        let replaced = unsafe { std::fs::File::from_raw_fd(number) };
        assert!(reactor.deregister(replaced.as_fd()).is_err());
    }
}
