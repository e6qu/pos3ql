//! The `CPU: user: ..., system: ..., elapsed: ...` line of maintenance
//! commands' `VERBOSE` reports, in `pg_rusage_show`'s layout. The figures are
//! pos3ql's own: user and system time are the whole server process's, since
//! sessions share it, and elapsed time is the session's.

use crate::util::StackStr;

#[derive(Clone, Copy)]
pub(crate) struct ResourceUsage {
    user: libc::timeval,
    system: libc::timeval,
    started: std::time::Instant,
}

fn process_times() -> (libc::timeval, libc::timeval) {
    // SAFETY: `getrusage` writes one `rusage` through the valid pointer.
    let mut usage: libc::rusage = unsafe { core::mem::zeroed() };
    // SAFETY: as above; `RUSAGE_SELF` cannot fail with a valid pointer.
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    assert_eq!(status, 0, "getrusage(RUSAGE_SELF) failed");
    (usage.ru_utime, usage.ru_stime)
}

/// Whole and hundredths of a second elapsed between two `timeval`s, borrowing
/// as `pg_rusage_show` does. `i128` holds each platform's field widths.
fn centiseconds(from: libc::timeval, to: libc::timeval) -> (i128, i128) {
    let mut seconds = i128::from(to.tv_sec) - i128::from(from.tv_sec);
    let mut micros = i128::from(to.tv_usec) - i128::from(from.tv_usec);
    if micros < 0 {
        seconds -= 1;
        micros += 1_000_000;
    }
    (seconds, micros / 10_000)
}

impl ResourceUsage {
    pub(crate) fn start() -> Self {
        let (user, system) = process_times();
        Self {
            user,
            system,
            started: std::time::Instant::now(),
        }
    }

    /// The usage since `start`, as PostgreSQL's DETAIL line shows it.
    pub(crate) fn show(&self) -> StackStr<128> {
        let (user, system) = process_times();
        let (user_seconds, user_hundredths) = centiseconds(self.user, user);
        let (system_seconds, system_hundredths) = centiseconds(self.system, system);
        let elapsed = self.started.elapsed();
        crate::stack_format!(
            128,
            "CPU: user: {}.{:02} s, system: {}.{:02} s, elapsed: {}.{:02} s",
            user_seconds,
            user_hundredths,
            system_seconds,
            system_hundredths,
            elapsed.as_secs(),
            elapsed.subsec_millis() / 10
        )
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    #[test]
    fn usage_line_has_postgresql_layout_without_allocating() {
        let usage = ResourceUsage::start();
        let line = crate::mem::guard::forbid_alloc(|| usage.show());
        let text = line.as_str();
        assert!(text.starts_with("CPU: user: "), "{text}");
        assert!(
            text.contains(" s, system: ") && text.contains(" s, elapsed: "),
            "{text}"
        );
        assert!(text.ends_with(" s"), "{text}");
    }

    #[test]
    fn hundredths_borrow_a_second() {
        let from = libc::timeval {
            tv_sec: 1,
            tv_usec: 990_000,
        };
        let to = libc::timeval {
            tv_sec: 3,
            tv_usec: 10_000,
        };
        assert_eq!(centiseconds(from, to), (1, 2));
    }
}
