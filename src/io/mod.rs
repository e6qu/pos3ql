//! I/O drivers.
//!
//! The replica core is a state machine; these modules feed it readiness
//! events and move bytes. The reactor is the production driver; a
//! deterministic simulator driver joins it for whole-cluster testing.

// The reactor's kernel queue is selected at compile time behind one
// interface: kqueue on macOS/BSD, epoll on Linux.
#[cfg(target_os = "linux")]
mod epoll;
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
mod kqueue;
pub mod reactor;

pub use reactor::{Event, Reactor, ReactorSetupError};
pub(crate) use reactor::{Interest, ReadinessQueue, Watched};

pub(crate) mod tcp;
