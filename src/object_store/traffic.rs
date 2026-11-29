//! Process-wide HTTP traffic from all object-store clients.

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Put,
    Get,
    RangeGet,
    ReadinessGet,
    List,
    Delete,
}

impl Operation {
    pub(super) fn get(ranged: bool) -> Self {
        if ranged { Self::RangeGet } else { Self::Get }
    }

    pub(super) fn is_get(self) -> bool {
        matches!(self, Self::Get | Self::RangeGet | Self::ReadinessGet)
    }

    pub(super) const fn http_method(self) -> &'static str {
        match self {
            Self::Put => "PUT",
            Self::Get | Self::RangeGet | Self::ReadinessGet | Self::List => "GET",
            Self::Delete => "DELETE",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Put => "put",
            Self::Get => "get",
            Self::RangeGet => "range_get",
            Self::ReadinessGet => "readiness_get",
            Self::List => "list",
            Self::Delete => "delete",
        }
    }

    pub(super) fn request(self) {
        COUNTERS[self as usize].requests.fetch_add(1, Relaxed);
    }

    pub(super) fn sent(self, bytes: usize) {
        COUNTERS[self as usize]
            .request_body_bytes
            .fetch_add(bytes as u64, Relaxed);
    }

    pub(super) fn received(self, bytes: usize) {
        COUNTERS[self as usize]
            .response_body_bytes
            .fetch_add(bytes as u64, Relaxed);
    }

    pub(super) fn error(self) {
        COUNTERS[self as usize].errors.fetch_add(1, Relaxed);
    }
}

const OPERATIONS: [Operation; 6] = [
    Operation::Put,
    Operation::Get,
    Operation::RangeGet,
    Operation::ReadinessGet,
    Operation::List,
    Operation::Delete,
];
struct Counters {
    requests: AtomicU64,
    request_body_bytes: AtomicU64,
    response_body_bytes: AtomicU64,
    errors: AtomicU64,
}

static COUNTERS: [Counters; OPERATIONS.len()] = [const {
    Counters {
        requests: AtomicU64::new(0),
        request_body_bytes: AtomicU64::new(0),
        response_body_bytes: AtomicU64::new(0),
        errors: AtomicU64::new(0),
    }
}; OPERATIONS.len()];

pub(crate) fn render(out: &mut impl fmt::Write) -> fmt::Result {
    render_metric(out, "requests", |counters| &counters.requests)?;
    render_metric(out, "request_body_bytes", |counters| {
        &counters.request_body_bytes
    })?;
    render_metric(out, "response_body_bytes", |counters| {
        &counters.response_body_bytes
    })?;
    render_metric(out, "errors", |counters| &counters.errors)
}

fn render_metric(
    out: &mut impl fmt::Write,
    name: &str,
    value: impl Fn(&Counters) -> &AtomicU64,
) -> fmt::Result {
    writeln!(out, "# TYPE pos3ql_object_store_{name}_total counter")?;
    for operation in OPERATIONS {
        writeln!(
            out,
            "pos3ql_object_store_{name}_total{{operation=\"{}\"}} {}",
            operation.label(),
            value(&COUNTERS[operation as usize]).load(Relaxed),
        )?;
    }
    Ok(())
}
