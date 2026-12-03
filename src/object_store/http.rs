//! Direct S3-compatible object-storage client: hand-rolled HTTP/1.1 over a
//! keep-alive TCP connection, with Signature Version 4 authentication.
//! Plaintext HTTP or TLS uses the isolated [`tls`] door. Every qualified
//! endpoint receives the same protocol; there are no provider branches.
//!
//! Request heads are assembled in a fixed buffer; bodies are written
//! straight from the caller's slice, so object size is not bounded by any
//! client buffer. Response bodies must fit the fixed response buffer —
//! reads use ranged GETs sized accordingly.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::config::{Config, ObjectStoreAddressing};
use crate::crypto::sha256::{HexDigest, sha256};
use crate::mem::budget::{Budget, BudgetError};
use crate::mem::buffer::FixedBuf;
use crate::object_store::{
    ByteRange, Credentials, EntityTag, Error, GetResult, ListCursor,
    MAX_LIST_PAGE_KEYS as LIST_MAX_KEYS, MAX_OBJECT_KEY_BYTES, Precondition,
};
use crate::stack_format;
use crate::util::StackStr;

use super::signature_v4::{SigningInput, format_timestamp, sign, signed_headers, uri_encode};

type S3Error = Error;

const MAX_ATTEMPTS: u32 = 3;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const EMPTY_SHA256_HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[derive(Debug)]
pub enum S3SetupError {
    Capacity(&'static str),
    Budget(BudgetError),
    Endpoint(&'static str),
    Bucket(&'static str),
    Region,
    AccessKey,
    SecretKey,
    SessionToken,
    Addressing(&'static str),
    Resolve(String, std::io::Error),
    Tls(String),
}

impl std::fmt::Display for S3SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capacity(message) => f.write_str(message),
            Self::Budget(e) => write!(f, "{e}"),
            Self::Endpoint(message) => write!(f, "bad object_store_endpoint: {message}"),
            Self::Bucket(message) => write!(f, "bad object_store_bucket: {message}"),
            Self::Region => write!(f, "bad object_store_region"),
            Self::AccessKey => write!(f, "bad object_store_access_key"),
            Self::SecretKey => write!(f, "bad object_store_secret_key"),
            Self::SessionToken => write!(f, "bad object_store_session_token"),
            Self::Addressing(message) => write!(f, "bad object_store_addressing: {message}"),
            Self::Resolve(endpoint, e) => {
                write!(f, "cannot resolve object_store_endpoint '{endpoint}': {e}")
            }
            Self::Tls(message) => write!(f, "tls: {message}"),
        }
    }
}

impl std::error::Error for S3SetupError {}

impl From<BudgetError> for S3SetupError {
    fn from(e: BudgetError) -> Self {
        Self::Budget(e)
    }
}

/// A parsed object-store authority. The wire Host header, TCP target, and TLS
/// server name derive from this one value instead of independently slicing a
/// free-form endpoint string.
struct Endpoint<'a> {
    authority: &'a str,
    tls_host: &'a str,
    port: &'a str,
    ipv6: bool,
}

impl<'a> Endpoint<'a> {
    fn parse(authority: &'a str) -> Result<Self, &'static str> {
        if authority.is_empty() {
            return Err("authority is empty");
        }
        if authority.contains(['/', '?', '#', '@']) || authority.contains("://") {
            return Err("use host:port, not a URL or path");
        }
        if let Some(rest) = authority.strip_prefix('[') {
            let (host, port) = rest
                .split_once("]:")
                .ok_or("IPv6 authority must be [host]:port")?;
            if host.is_empty() {
                return Err("host is empty");
            }
            if host.parse::<std::net::Ipv6Addr>().is_err() {
                return Err("invalid IPv6 host");
            }
            parse_port(port)?;
            return Ok(Self {
                authority,
                tls_host: host,
                port,
                ipv6: true,
            });
        }
        let (host, port) = authority
            .rsplit_once(':')
            .ok_or("authority must include a port")?;
        if host.is_empty() || host.contains(':') {
            return Err("IPv6 authority must be bracketed and include a port");
        }
        if host.starts_with('.')
            || host.ends_with('.')
            || host.contains("..")
            || !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        {
            return Err("host must be a DNS name or IP address");
        }
        parse_port(port)?;
        Ok(Self {
            authority,
            tls_host: host,
            port,
            ipv6: false,
        })
    }
}

fn parse_port(port: &str) -> Result<(), &'static str> {
    match port.parse::<u16>() {
        Ok(1..) => Ok(()),
        _ => Err("port must be in 1..=65535"),
    }
}

use super::traffic::Operation;
use crate::io::{Interest, ReadinessQueue, Watched};
use crate::object_store::tls;

pub struct S3Client {
    host_header: String,
    /// Resolved once at startup: `TcpStream::connect` on a string would
    /// allocate (ToSocketAddrs builds a Vec), which is forbidden after the
    /// freeze.
    connect_addr: std::net::SocketAddr,
    bucket: String,
    key_prefix: String,
    region: String,
    credentials: Credentials,
    addressing: ObjectStoreAddressing,
    /// Dropping the transport removes its reactor registration first.
    stream: Option<Watched<tls::Transport>>,
    /// TLS client state when object-store TLS is on (built at startup).
    tls_context: Option<tls::TlsContext>,
    head: FixedBuf,
    body: FixedBuf,
    clock: fn() -> i64,
    /// A non-blocking GET in progress: the response is being read
    /// incrementally, advanced by the reactor when the socket is ready.
    pending: Option<PendingRequest>,
    async_gets: bool,
}

enum PendingRequest {
    Sending {
        method: Operation,
        head_sent: usize,
        body_sent: usize,
        body_len: usize,
    },
    Receiving {
        method: Operation,
        response: PendingResponse,
    },
}

impl PendingRequest {
    fn method(&self) -> Operation {
        match self {
            Self::Sending { method, .. } | Self::Receiving { method, .. } => *method,
        }
    }
}

enum PendingResponse {
    Head,
    Body {
        head: ResponseHead,
        progress: BodyProgress,
    },
}

enum BodyProgress {
    Length(usize),
    ChunkSize,
    ChunkData(usize),
    ChunkTerminator,
    Trailers(usize),
    Complete,
}

/// HTTP response metadata shared by verbs which either require an object
/// generation (GET/PUT) or intentionally discard it (LIST/DELETE).
struct Response {
    len: usize,
    etag: Option<EntityTag>,
    close: bool,
}

/// A parsed HTTP response head. A body has exactly one framing rule.
#[derive(Clone, Copy)]
struct ResponseHead {
    status: u16,
    etag: Option<EntityTag>,
    framing: BodyFraming,
    close: bool,
}

#[derive(Clone, Copy)]
enum BodyFraming {
    ContentLength(usize),
    Chunked,
    Empty,
}

fn system_clock() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before 1970")
        .as_secs() as i64
}

fn valid_bucket(bucket: &str) -> bool {
    let bytes = bucket.as_bytes();
    (3..=63).contains(&bytes.len())
        && bytes
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes
            .last()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
        })
        && !bucket.contains("..")
        && !bucket.split('.').all(|part| part.parse::<u8>().is_ok())
}

impl S3Client {
    pub(crate) fn budget_bytes(config: &Config) -> usize {
        config.object_store_head_bytes + config.object_store_response_bytes
    }

    pub fn new(config: &Config, budget: &mut Budget) -> Result<Self, S3SetupError> {
        for (name, size) in [
            (
                "object_store_head_bytes must be greater than zero",
                config.object_store_head_bytes,
            ),
            (
                "object_store_response_bytes must be greater than zero",
                config.object_store_response_bytes,
            ),
        ] {
            if size == 0 {
                return Err(S3SetupError::Capacity(name));
            }
        }
        if !valid_bucket(&config.object_store_bucket) {
            return Err(S3SetupError::Bucket(
                "must be a 3..=63 byte DNS-compatible S3 bucket name",
            ));
        }
        if config.object_store_region.is_empty()
            || !config
                .object_store_region
                .bytes()
                .all(|byte| (0x21..=0x7e).contains(&byte))
            || config.object_store_region.len() > 64
            || config.object_store_region.contains('/')
        {
            return Err(S3SetupError::Region);
        }
        let credentials = Credentials::from_config(config).map_err(|error| match error {
            "bad object_store_access_key" => S3SetupError::AccessKey,
            "bad object_store_secret_key" => S3SetupError::SecretKey,
            _ => S3SetupError::SessionToken,
        })?;
        let endpoint =
            Endpoint::parse(&config.object_store_endpoint).map_err(S3SetupError::Endpoint)?;
        let (host_header, tls_host) = match config.object_store_addressing {
            ObjectStoreAddressing::Path => (
                endpoint.authority.to_string(),
                endpoint.tls_host.to_string(),
            ),
            ObjectStoreAddressing::VirtualHosted => {
                if endpoint.ipv6 || endpoint.tls_host.parse::<std::net::Ipv4Addr>().is_ok() {
                    return Err(S3SetupError::Addressing(
                        "virtual_hosted requires a DNS endpoint",
                    ));
                }
                (
                    format!(
                        "{}.{}:{}",
                        config.object_store_bucket, endpoint.tls_host, endpoint.port
                    ),
                    format!("{}.{}", config.object_store_bucket, endpoint.tls_host),
                )
            }
        };
        let connect_addr = {
            use std::net::ToSocketAddrs;
            config
                .object_store_endpoint
                .to_socket_addrs()
                .map_err(|e| S3SetupError::Resolve(config.object_store_endpoint.clone(), e))?
                .next()
                .ok_or_else(|| {
                    S3SetupError::Resolve(
                        config.object_store_endpoint.clone(),
                        std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses"),
                    )
                })?
        };
        Ok(Self {
            host_header,
            connect_addr,
            bucket: config.object_store_bucket.clone(),
            key_prefix: config.object_store_prefix.clone(),
            region: config.object_store_region.clone(),
            credentials,
            addressing: config.object_store_addressing,
            stream: None,
            tls_context: if config.object_store_tls {
                Some(
                    tls::build_context(&tls_host, &config.object_store_tls_ca_file)
                        .map_err(S3SetupError::Tls)?,
                )
            } else {
                None
            },
            head: FixedBuf::new(budget, "object_store_head", config.object_store_head_bytes)?,
            body: FixedBuf::new(
                budget,
                "object_store_response",
                config.object_store_response_bytes,
            )?,
            clock: system_clock,
            pending: None,
            async_gets: false,
        })
    }

    pub(crate) fn replace_credentials(&mut self, credentials: Credentials) {
        self.clear_pending();
        self.stream = None;
        self.credentials = credentials;
    }

    pub(crate) fn credentials(&self) -> Credentials {
        self.credentials
    }

    #[cfg(test)]
    pub fn with_clock(&mut self, clock: fn() -> i64) {
        self.clock = clock;
    }

    /// Uploads an object. Returns its ETag.
    pub fn put(
        &mut self,
        key: &str,
        body: &[u8],
        precondition: Precondition,
    ) -> Result<EntityTag, S3Error> {
        let payload_hash = HexDigest::of(&sha256(body));
        let result = self.request(
            Operation::Put,
            key,
            "",
            body,
            payload_hash.as_str(),
            precondition,
            None,
        )?;
        result
            .etag
            .ok_or(S3Error::Protocol("PUT response missing ETag"))
    }

    /// Downloads an object (or a byte range, inclusive). The bytes are in
    /// [`Self::body_bytes`] afterwards. When a non-blocking GET is in
    /// progress, advances it instead of starting a new request.
    pub fn get(&mut self, key: &str, range: Option<ByteRange>) -> Result<GetResult, S3Error> {
        self.get_with_operation(key, range, Operation::get(range.is_some()))
    }

    pub(super) fn get_readiness_probe(&mut self, key: &str) -> Result<GetResult, S3Error> {
        self.get_with_operation(key, None, Operation::ReadinessGet)
    }

    fn get_with_operation(
        &mut self,
        key: &str,
        range: Option<ByteRange>,
        operation: Operation,
    ) -> Result<GetResult, S3Error> {
        if self.pending.is_some() {
            return self.advance_pending();
        }
        if !self.async_gets {
            let response = self.request(
                operation,
                key,
                "",
                &[],
                EMPTY_SHA256_HEX,
                Precondition::None,
                range,
            )?;
            return Ok(GetResult {
                len: response.len,
                etag: response
                    .etag
                    .ok_or(S3Error::Protocol("GET response missing ETag"))?,
            });
        }
        self.begin_nonblocking(operation, key, "", &[], Precondition::None, range)?;
        self.advance_pending()
    }

    /// The caller retains the immutable body through completion or cancellation.
    pub(crate) fn begin_put(
        &mut self,
        key: &str,
        body: &[u8],
        precondition: Precondition<'_>,
    ) -> Result<EntityTag, S3Error> {
        self.begin_nonblocking(Operation::Put, key, "", body, precondition, None)?;
        self.advance_put(body)
    }

    pub(crate) fn advance_put(&mut self, body: &[u8]) -> Result<EntityTag, S3Error> {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.method() == Operation::Put)
        {
            return Err(S3Error::Protocol("no pending PUT"));
        }
        self.advance_request(body)?
            .etag
            .ok_or(S3Error::Protocol("PUT response missing ETag"))
    }

    pub(crate) fn pending_wants_write(&self) -> bool {
        matches!(self.pending, Some(PendingRequest::Sending { .. }))
            || self
                .stream
                .as_ref()
                .is_some_and(|stream| stream.wants_write())
    }

    fn begin_nonblocking(
        &mut self,
        method: Operation,
        key: &str,
        query: &str,
        body: &[u8],
        precondition: Precondition<'_>,
        range: Option<ByteRange>,
    ) -> Result<(), S3Error> {
        if self.pending.is_some() {
            return Err(S3Error::Protocol("object client already owns a request"));
        }
        let payload_hash = HexDigest::of(&sha256(body));
        self.build_head(
            method.http_method(),
            key,
            query,
            body.len() as u64,
            payload_hash.as_str(),
            precondition,
            range,
        )?;
        if self.stream.is_none() {
            let stream =
                crate::io::tcp::connect(self.connect_addr).map_err(|error| S3Error::Io {
                    context: "connect",
                    kind: error.kind(),
                    detail: StackStr::new(),
                })?;
            self.stream = Some(Watched::new(match &self.tls_context {
                Some(context) => tls::Transport::tls(stream, &context.config, &context.server_name)
                    .map_err(|error| S3Error::Io {
                        context: "tls",
                        kind: error.kind(),
                        detail: StackStr::new(),
                    })?,
                None => tls::Transport::plain(stream),
            }));
        }
        self.stream
            .as_ref()
            .expect("connected transport")
            .set_nonblocking(true)
            .map_err(|error| S3Error::Io {
                context: "set_nonblocking",
                kind: error.kind(),
                detail: StackStr::new(),
            })?;
        self.body.clear();
        self.pending = Some(PendingRequest::Sending {
            method,
            head_sent: 0,
            body_sent: 0,
            body_len: body.len(),
        });
        Ok(())
    }

    fn advance_request(&mut self, body: &[u8]) -> Result<Response, S3Error> {
        let result = self.advance_request_inner(body);
        if result
            .as_ref()
            .is_err_and(|error| !matches!(error, S3Error::WouldBlock))
        {
            self.clear_pending();
        }
        result
    }

    fn advance_request_inner(&mut self, body: &[u8]) -> Result<Response, S3Error> {
        if let Some(PendingRequest::Sending {
            method,
            head_sent,
            body_sent,
            body_len,
        }) = &mut self.pending
        {
            if body.len() != *body_len {
                return Err(S3Error::Protocol(
                    "pending object request body length changed",
                ));
            }
            let stream = self
                .stream
                .as_mut()
                .expect("pending request owns transport");
            let io = |error: std::io::Error| S3Error::Io {
                context: "send request",
                kind: error.kind(),
                detail: StackStr::new(),
            };
            if !stream.connected().map_err(io)? {
                return Err(S3Error::WouldBlock);
            }
            stream.flush_nonblocking().map_err(io)?;
            match stream.read_nonblocking(&mut []) {
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(io(error)),
            }
            // Bound a turn even if the peer continuously drains uploads.
            let mut remaining = 64 * 1024usize;
            while remaining != 0 && (*head_sent < self.head.len() || *body_sent < body.len()) {
                let sending_head = *head_sent < self.head.len();
                let (bytes, sent) = if sending_head {
                    (self.head.readable(), &mut *head_sent)
                } else {
                    (body, &mut *body_sent)
                };
                let end = bytes.len().min(sent.saturating_add(remaining));
                match stream.queue_nonblocking(&bytes[*sent..end]) {
                    Ok(0) => return Err(S3Error::WouldBlock),
                    Ok(count) => {
                        *sent += count;
                        remaining -= count;
                        if sending_head {
                            if *sent == bytes.len() {
                                method.request();
                            }
                        } else {
                            method.sent(count);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        return Err(S3Error::WouldBlock);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(io(error)),
                }
                stream.flush_nonblocking().map_err(io)?;
            }
            stream.flush_nonblocking().map_err(io)?;
            if *head_sent != self.head.len() || *body_sent != body.len() || stream.wants_write() {
                return Err(S3Error::WouldBlock);
            }
            let method = *method;
            self.head.clear();
            self.pending = Some(PendingRequest::Receiving {
                method,
                response: PendingResponse::Head,
            });
        }
        self.advance_response()
    }

    /// Enables reactor-driven object reads. This is configured once by the
    /// server for the block-store client; all other clients retain blocking
    /// request semantics.
    pub fn enable_async_gets(&mut self) {
        self.async_gets = true;
    }

    pub fn disable_async_gets(&mut self) {
        assert!(
            self.pending.is_none(),
            "cannot switch a pending GET to blocking"
        );
        self.async_gets = false;
    }

    /// Whether a request is in flight.
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The socket of the owned request, for the owner's own readiness wait.
    pub fn pending_fd(&self) -> Option<std::os::fd::RawFd> {
        if self.pending.is_some() {
            self.stream.as_ref().map(|s| s.raw_fd())
        } else {
            None
        }
    }

    /// Watches the owned request's socket on `queue` with `token`, or stops
    /// watching an idle connection. The registration lives with the socket,
    /// so closing it cannot strand a registration. Returns whether a request
    /// is watched.
    pub(crate) fn watch_pending(
        &mut self,
        queue: &ReadinessQueue,
        token: u64,
    ) -> std::io::Result<bool> {
        let write = self.pending_wants_write();
        let Some(stream) = self.stream.as_mut() else {
            return Ok(false);
        };
        if self.pending.is_none() {
            stream.unwatch()?;
            return Ok(false);
        }
        stream.watch(
            queue,
            Interest {
                token,
                read: true,
                write,
            },
        )?;
        Ok(true)
    }

    /// Cancels an owned request by closing its transport. A sent write may
    /// already have landed; cancellation does not establish a rollback.
    pub fn clear_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            let sent = match &pending {
                PendingRequest::Sending { head_sent, .. } => *head_sent == self.head.len(),
                PendingRequest::Receiving { .. } => true,
            };
            if sent {
                pending.method().error();
            }
            self.stream = None; // force reconnect
        }
    }

    /// Reads more of the pending GET response. Returns `Ok` when the full
    /// response is available, or `Err(WouldBlock)` when more data is needed.
    pub fn advance_pending(&mut self) -> Result<GetResult, S3Error> {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.method().is_get())
        {
            return Err(S3Error::Protocol("no pending GET"));
        }
        let response = self.advance_request(&[])?;
        Ok(GetResult {
            len: response.len,
            etag: response
                .etag
                .ok_or(S3Error::Protocol("GET response missing ETag"))?,
        })
    }

    fn advance_response(&mut self) -> Result<Response, S3Error> {
        let stream = self.stream.as_mut().expect("pending implies connected");
        let Some(PendingRequest::Receiving { method, response }) = self.pending.as_mut() else {
            return Err(S3Error::Protocol(
                "object response requested before sending",
            ));
        };
        let response_head = loop {
            let need_bytes = match response {
                PendingResponse::Head => {
                    if let Some(end) = find_head_end(self.head.readable()) {
                        let head = parse_head(&self.head.readable()[..end])?;
                        let progress = match head.framing {
                            BodyFraming::ContentLength(length) => {
                                if length > self.body.capacity() {
                                    return Err(S3Error::ResponseTooLarge {
                                        content_length: length,
                                        capacity: self.body.capacity(),
                                    });
                                }
                                BodyProgress::Length(length)
                            }
                            BodyFraming::Chunked => BodyProgress::ChunkSize,
                            BodyFraming::Empty => BodyProgress::Complete,
                        };
                        self.head.consume(end);
                        *response = PendingResponse::Body { head, progress };
                        false
                    } else {
                        true
                    }
                }
                PendingResponse::Body { head, progress } => match progress {
                    BodyProgress::Complete => break *head,
                    BodyProgress::Length(remaining) | BodyProgress::ChunkData(remaining) => {
                        let count = (*remaining).min(self.head.len());
                        if count > self.body.capacity() - self.body.len() {
                            return Err(S3Error::ResponseTooLarge {
                                content_length: self.body.len().saturating_add(*remaining),
                                capacity: self.body.capacity(),
                            });
                        }
                        assert!(self.body.append(&self.head.readable()[..count]));
                        if count != 0 {
                            method.received(count);
                        }
                        self.head.consume(count);
                        *remaining -= count;
                        if *remaining == 0 {
                            *progress = if matches!(progress, BodyProgress::Length(_)) {
                                BodyProgress::Complete
                            } else {
                                BodyProgress::ChunkTerminator
                            };
                            false
                        } else {
                            self.head.is_empty()
                        }
                    }
                    BodyProgress::ChunkSize => {
                        if let Some(end) = self
                            .head
                            .readable()
                            .windows(2)
                            .position(|bytes| bytes == b"\r\n")
                        {
                            let line = core::str::from_utf8(&self.head.readable()[..end])
                                .map_err(|_| S3Error::Protocol("invalid chunk size"))?;
                            let number = line.split(';').next().unwrap_or("").trim();
                            if number.is_empty()
                                || !number.bytes().all(|byte| byte.is_ascii_hexdigit())
                            {
                                return Err(S3Error::Protocol("invalid chunk size"));
                            }
                            let count = usize::from_str_radix(number, 16)
                                .map_err(|_| S3Error::Protocol("invalid chunk size"))?;
                            self.head.consume(end + 2);
                            *progress = if count == 0 {
                                BodyProgress::Trailers(0)
                            } else {
                                BodyProgress::ChunkData(count)
                            };
                            false
                        } else {
                            true
                        }
                    }
                    BodyProgress::ChunkTerminator => {
                        if self.head.len() < 2 {
                            true
                        } else {
                            if &self.head.readable()[..2] != b"\r\n" {
                                return Err(S3Error::Protocol("invalid chunk terminator"));
                            }
                            self.head.consume(2);
                            *progress = BodyProgress::ChunkSize;
                            false
                        }
                    }
                    BodyProgress::Trailers(total) => {
                        if let Some(end) = self
                            .head
                            .readable()
                            .windows(2)
                            .position(|bytes| bytes == b"\r\n")
                        {
                            *total = total.saturating_add(end + 2);
                            if *total > self.head.capacity() {
                                return Err(S3Error::Protocol("response trailers too large"));
                            }
                            self.head.consume(end + 2);
                            if end == 0 {
                                *progress = BodyProgress::Complete;
                            }
                            false
                        } else {
                            true
                        }
                    }
                },
            };
            if !need_bytes {
                continue;
            }
            let space = self.head.writable();
            if space.is_empty() {
                return Err(S3Error::Protocol("response head or chunk line too large"));
            }
            match stream.read_nonblocking(space) {
                Ok(0) => {
                    return Err(S3Error::Io {
                        context: "read response",
                        kind: std::io::ErrorKind::UnexpectedEof,
                        detail: StackStr::new(),
                    });
                }
                Ok(count) => self.head.advance(count),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return Err(S3Error::WouldBlock);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(S3Error::Io {
                        context: "read response",
                        kind: error.kind(),
                        detail: StackStr::new(),
                    });
                }
            }
        };
        if response_head.close || stream.set_nonblocking(false).is_err() {
            self.stream = None;
        }
        let method = *method;
        self.pending = None;
        if !(200..300).contains(&response_head.status) {
            method.error();
            return Err(status_error(response_head.status, self.body.readable()));
        }
        Ok(Response {
            len: self.body.len(),
            etag: response_head.etag,
            close: response_head.close,
        })
    }

    pub fn body_bytes(&self) -> &[u8] {
        self.body.readable()
    }

    /// Largest response body this client can hold; ranged reads size
    /// themselves to it.
    pub fn response_capacity(&self) -> usize {
        self.body.capacity()
    }

    pub(crate) fn delete_nonblocking(&mut self, key: &str) -> Result<(), S3Error> {
        match self.pending.as_ref().map(PendingRequest::method) {
            None => {
                self.begin_nonblocking(Operation::Delete, key, "", &[], Precondition::None, None)?
            }
            Some(Operation::Delete) => {}
            Some(_) => return Err(S3Error::Protocol("pending request is not DELETE")),
        }
        match self.advance_request(&[]) {
            Ok(_) => Ok(()),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// A single response never runs callbacks before all its keys and cursor
    /// validate. The caller retains this exact cursor while the socket waits.
    pub(crate) fn list_page(
        &mut self,
        prefix: &str,
        cursor: ListCursor,
        limit: usize,
        each: impl FnMut(&str),
    ) -> Result<Option<ListCursor>, S3Error> {
        let query = self.list_query(prefix, cursor, limit)?;
        match self.pending.as_ref().map(PendingRequest::method) {
            None => self.begin_nonblocking(
                Operation::List,
                "",
                query.as_str(),
                &[],
                Precondition::None,
                None,
            )?,
            Some(Operation::List) => {}
            Some(_) => return Err(S3Error::Protocol("pending request is not LIST")),
        }
        self.advance_request(&[])?;
        self.visit_list_page(prefix, cursor, limit, each)
    }

    fn list_query(
        &self,
        prefix: &str,
        cursor: ListCursor,
        limit: usize,
    ) -> Result<StackStr<6400>, S3Error> {
        if limit == 0
            || limit > LIST_MAX_KEYS
            || (!cursor.after.is_empty() && !cursor.after.as_str().starts_with(prefix))
            || self.key_prefix.len() + prefix.len() > MAX_OBJECT_KEY_BYTES
            || self.key_prefix.len() + cursor.after.len() > MAX_OBJECT_KEY_BYTES
        {
            return Err(S3Error::Protocol("invalid list page range"));
        }
        use core::fmt::Write as _;
        let mut query = StackStr::<6400>::new();
        if let Some(token) = cursor.token {
            let _ = query.write_str("continuation-token=");
            let _ = uri_encode(&mut query, token.as_str(), false);
            let _ = query.write_char('&');
        }
        let _ = write!(
            query,
            "encoding-type=url&list-type=2&max-keys={limit}&prefix="
        );
        let _ = uri_encode(&mut query, &self.key_prefix, false);
        let _ = uri_encode(&mut query, prefix, false);
        if cursor.token.is_none() && !cursor.after.is_empty() {
            let _ = query.write_str("&start-after=");
            let _ = uri_encode(&mut query, &self.key_prefix, false);
            let _ = uri_encode(&mut query, cursor.after.as_str(), false);
        }
        if query.is_truncated() {
            return Err(S3Error::Protocol("list query overflow"));
        }
        Ok(query)
    }

    fn visit_list_page(
        &self,
        prefix: &str,
        cursor: ListCursor,
        limit: usize,
        mut each: impl FnMut(&str),
    ) -> Result<Option<ListCursor>, S3Error> {
        let xml = core::str::from_utf8(self.body.readable())
            .map_err(|_| S3Error::Protocol("list response is not UTF-8"))?;
        if !xml.trim_end().ends_with("</ListBucketResult>")
            || xml.matches("<IsTruncated>").count() != 1
            || xml.matches("</IsTruncated>").count() != 1
            || xml.matches("<Key>").count() != xml.matches("</Key>").count()
            || xml.matches("<NextContinuationToken>").count() > 1
            || xml.matches("<NextContinuationToken>").count()
                != xml.matches("</NextContinuationToken>").count()
        {
            return Err(S3Error::Protocol("malformed list page"));
        }
        let truncated = match extract_xml_text(xml, "IsTruncated") {
            Some("true") => true,
            Some("false") => false,
            Some(_) => return Err(S3Error::Protocol("invalid IsTruncated value")),
            None => return Err(S3Error::Protocol("list response missing IsTruncated")),
        };
        let token = extract_xml_text(xml, "NextContinuationToken")
            .map(decode_xml_text::<1024>)
            .transpose()?;
        if truncated
            && (token.is_none()
                || token.as_ref().is_some_and(|next| next.is_empty())
                || token == cursor.token)
        {
            return Err(S3Error::Protocol("list continuation token did not advance"));
        }
        let mut last = cursor.after;
        // Validation precedes every callback, including for a malformed later key.
        for emit in [false, true] {
            let mut rest = xml;
            let mut count = 0;
            if emit {
                last = cursor.after;
            }
            while let Some(encoded_key) = extract_xml_text(rest, "Key") {
                let key = percent_decode::<MAX_OBJECT_KEY_BYTES>(encoded_key)?;
                let logical = key
                    .as_str()
                    .strip_prefix(self.key_prefix.as_str())
                    .ok_or(S3Error::Protocol("listed key outside configured prefix"))?;
                if !logical.starts_with(prefix) {
                    return Err(S3Error::Protocol("listed key outside requested prefix"));
                }
                if !last.is_empty() && logical <= last.as_str() {
                    return Err(S3Error::Protocol("listed keys are not strictly ordered"));
                }
                count += 1;
                if count > limit {
                    return Err(S3Error::Protocol("list page exceeds requested key count"));
                }
                if emit {
                    each(logical);
                }
                last = StackStr::from_str(logical);
                let end = rest
                    .find("</Key>")
                    .ok_or(S3Error::Protocol("unterminated list key"))?
                    + 6;
                rest = &rest[end..];
            }
        }
        Ok(truncated.then_some(ListCursor { token, after: last }))
    }

    pub fn delete(&mut self, key: &str) -> Result<(), S3Error> {
        match self.request(
            Operation::Delete,
            key,
            "",
            &[],
            EMPTY_SHA256_HEX,
            Precondition::None,
            None,
        ) {
            Ok(_) => Ok(()),
            Err(e) if e.is_not_found() => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Lists all logical keys under `prefix` through paginated ListObjectsV2.
    pub fn list(&mut self, prefix: &str, each: impl FnMut(&str)) -> Result<usize, S3Error> {
        self.list_inner(prefix, "", None, each)
    }

    /// Lists a bounded, forward-only page of logical keys.
    pub fn list_batch(
        &mut self,
        prefix: &str,
        after: &str,
        limit: usize,
        each: impl FnMut(&str),
    ) -> Result<usize, S3Error> {
        if limit == 0 || (!after.is_empty() && !after.starts_with(prefix)) {
            return Err(S3Error::Protocol("invalid bounded list range"));
        }
        self.list_inner(prefix, after, Some(limit), each)
    }

    fn list_inner(
        &mut self,
        prefix: &str,
        after: &str,
        limit: Option<usize>,
        mut each: impl FnMut(&str),
    ) -> Result<usize, S3Error> {
        if self.key_prefix.len() + prefix.len() > MAX_OBJECT_KEY_BYTES
            || self.key_prefix.len() + after.len() > MAX_OBJECT_KEY_BYTES
        {
            return Err(S3Error::Protocol("list prefix exceeds S3 key limit"));
        }
        let mut count = 0;
        let mut continuation: Option<StackStr<1024>> = None;
        let mut last_key = StackStr::<MAX_OBJECT_KEY_BYTES>::from_str(after);
        loop {
            let mut query = StackStr::<6400>::new();
            {
                use core::fmt::Write;
                if let Some(token) = &continuation {
                    let _ = query.write_str("continuation-token=");
                    let _ = uri_encode(&mut query, token.as_str(), false);
                    let _ = query.write_char('&');
                }
                let _ = query.write_str("encoding-type=url&list-type=2");
                if let Some(limit) = limit {
                    let _ = write!(query, "&max-keys={}", (limit - count).min(LIST_MAX_KEYS));
                }
                let _ = query.write_str("&prefix=");
                let _ = uri_encode(&mut query, &self.key_prefix, false);
                let _ = uri_encode(&mut query, prefix, false);
                if continuation.is_none() && !after.is_empty() {
                    let _ = query.write_str("&start-after=");
                    let _ = uri_encode(&mut query, &self.key_prefix, false);
                    let _ = uri_encode(&mut query, after, false);
                }
            }
            if query.is_truncated() {
                return Err(S3Error::Protocol("list query overflow"));
            }
            self.request(
                Operation::List,
                "",
                query.as_str(),
                &[],
                EMPTY_SHA256_HEX,
                Precondition::None,
                None,
            )?;
            let page_limit =
                limit.map_or(LIST_MAX_KEYS, |limit| (limit - count).min(LIST_MAX_KEYS));
            let next = self.visit_list_page(
                prefix,
                ListCursor {
                    token: continuation,
                    after: last_key,
                },
                page_limit,
                |key| {
                    each(key);
                    count += 1;
                },
            )?;
            if limit.is_some_and(|limit| count == limit) {
                return Ok(count);
            }
            let Some(next) = next else {
                return Ok(count);
            };
            last_key = next.after;
            continuation = next.token;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal seam shared by every S3 operation"
    )]
    fn request(
        &mut self,
        method: Operation,
        key: &str,
        query: &str,
        body: &[u8],
        payload_hash: &str,
        precondition: Precondition,
        range: Option<ByteRange>,
    ) -> Result<Response, S3Error> {
        if self.pending.is_some() {
            return Err(S3Error::Protocol("object client already owns a request"));
        }
        let mut last: Option<S3Error> = None;
        for attempt in 0..MAX_ATTEMPTS {
            if attempt > 0 {
                self.stream = None; // reconnect
                std::thread::sleep(Duration::from_millis(100 << attempt));
            }
            match self.attempt(method, key, query, body, payload_hash, precondition, range) {
                Ok(r) => return Ok(r),
                Err(e @ S3Error::Io { .. }) => last = Some(e),
                Err(e @ S3Error::Status { .. }) if e.is_retryable() => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.expect("at least one attempt ran"))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal seam shared by every S3 operation"
    )]
    fn attempt(
        &mut self,
        method: Operation,
        key: &str,
        query: &str,
        body: &[u8],
        payload_hash: &str,
        precondition: Precondition,
        range: Option<ByteRange>,
    ) -> Result<Response, S3Error> {
        self.send_head_and_connect(
            method.http_method(),
            key,
            query,
            body.len() as u64,
            payload_hash,
            precondition,
            range,
        )?;
        method.request();
        let stream = self.stream.as_mut().expect("connected above");
        let send = (|| {
            let mut remaining = body;
            while !remaining.is_empty() {
                match stream.write(remaining) {
                    Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                    Ok(count) => {
                        method.sent(count);
                        remaining = &remaining[count..];
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
            stream.flush()
        })();
        if let Err(e) = send {
            method.error();
            self.stream = None;
            return Err(S3Error::Io {
                context: "send body",
                kind: e.kind(),
                detail: StackStr::new(),
            });
        }

        // Receive: reuse `head` for the response head.
        self.head.clear();
        self.body.clear();
        let result = read_response(stream, &mut self.head, &mut self.body);
        if !self.body.is_empty() {
            method.received(self.body.len());
        }
        match result {
            Ok(response) => {
                if response.close {
                    self.stream = None;
                }
                Ok(response)
            }
            Err(e) => {
                method.error();
                self.stream = None;
                Err(e)
            }
        }
    }

    /// Builds, signs, and sends one S3-compatible request head.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal seam shared by every S3 operation"
    )]
    fn send_head_and_connect(
        &mut self,
        method: &str,
        key: &str,
        query: &str,
        content_length: u64,
        payload_hash: &str,
        precondition: Precondition,
        range: Option<ByteRange>,
    ) -> Result<(), S3Error> {
        self.build_head(
            method,
            key,
            query,
            content_length,
            payload_hash,
            precondition,
            range,
        )?;
        self.send_head()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one signing boundary for synchronous and reactor requests"
    )]
    fn build_head(
        &mut self,
        method: &str,
        key: &str,
        query: &str,
        content_length: u64,
        payload_hash: &str,
        precondition: Precondition,
        range: Option<ByteRange>,
    ) -> Result<(), S3Error> {
        if self.key_prefix.len() + key.len() > MAX_OBJECT_KEY_BYTES {
            return Err(S3Error::Protocol("object key exceeds S3 key limit"));
        }
        let mut uri = StackStr::<3200>::new();
        {
            use core::fmt::Write;
            let _ = uri.write_char('/');
            if self.addressing == ObjectStoreAddressing::Path {
                let _ = uri_encode(&mut uri, &self.bucket, false);
            }
            if !key.is_empty() {
                if self.addressing == ObjectStoreAddressing::Path {
                    let _ = uri.write_char('/');
                }
                let _ = uri_encode(&mut uri, &self.key_prefix, true);
                let _ = uri_encode(&mut uri, key, true);
            }
            if uri.is_truncated() {
                return Err(S3Error::Protocol("key too long"));
            }
        }

        let timestamp = format_timestamp((self.clock)());
        let base_headers = [
            ("host", self.host_header.as_str()),
            ("x-amz-content-sha256", payload_hash),
            ("x-amz-date", timestamp.as_str()),
        ];
        let token_headers = [
            ("host", self.host_header.as_str()),
            ("x-amz-content-sha256", payload_hash),
            ("x-amz-date", timestamp.as_str()),
            ("x-amz-security-token", self.credentials.session_token()),
        ];
        let signed = if self.credentials.session_token().is_empty() {
            &base_headers[..]
        } else {
            &token_headers[..]
        };
        let signature = sign(
            self.credentials.secret_key(),
            &SigningInput {
                method,
                uri: uri.as_str(),
                query,
                headers: signed,
                payload_sha256_hex: payload_hash,
                timestamp: timestamp.as_str(),
                region: &self.region,
            },
        );
        let mut signed_names = StackStr::<96>::new();
        signed_headers(&mut signed_names, signed);
        if signed_names.is_truncated() {
            return Err(S3Error::Protocol("signed-header list overflow"));
        }

        self.head.clear();
        {
            use core::fmt::Write;
            let head = &mut self.head;
            let full = |r: core::fmt::Result| r.map_err(|_| S3Error::Protocol("head overflow"));
            full(write!(head, "{method} {}", uri.as_str()))?;
            if !query.is_empty() {
                full(write!(head, "?{query}"))?;
            }
            full(write!(head, " HTTP/1.1\r\nhost: {}\r\n", self.host_header))?;
            full(write!(head, "x-amz-content-sha256: {payload_hash}\r\n"))?;
            full(write!(head, "x-amz-date: {}\r\n", timestamp.as_str()))?;
            if !self.credentials.session_token().is_empty() {
                full(write!(
                    head,
                    "x-amz-security-token: {}\r\n",
                    self.credentials.session_token()
                ))?;
            }
            match precondition {
                Precondition::None => {}
                Precondition::IfNoneMatchAny => {
                    full(write!(head, "if-none-match: *\r\n"))?;
                }
                Precondition::IfMatch(etag) => {
                    full(write!(head, "if-match: {}\r\n", etag.as_str()))?;
                }
            }
            if let Some(range) = range {
                full(write!(
                    head,
                    "range: bytes={}-{}\r\n",
                    range.first(),
                    range.last()
                ))?;
            }
            full(write!(head, "content-length: {content_length}\r\n"))?;
            full(write!(
                head,
                "authorization: AWS4-HMAC-SHA256 Credential={}/{}/{}/s3/aws4_request, SignedHeaders={}, Signature={}\r\n\r\n",
                self.credentials.access_key(),
                &timestamp.as_str()[..8],
                self.region,
                signed_names.as_str(),
                signature.hex.as_str()
            ))?;
        }

        Ok(())
    }

    fn send_head(&mut self) -> Result<(), S3Error> {
        // Send.
        let io = |context: &'static str| {
            move |e: std::io::Error| S3Error::Io {
                context,
                kind: e.kind(),
                detail: StackStr::new(),
            }
        };
        if self.stream.is_none() {
            let stream = TcpStream::connect(self.connect_addr).map_err(io("connect"))?;
            stream
                .set_read_timeout(Some(IO_TIMEOUT))
                .map_err(io("timeout"))?;
            stream
                .set_write_timeout(Some(IO_TIMEOUT))
                .map_err(io("timeout"))?;
            stream.set_nodelay(true).map_err(io("nodelay"))?;
            self.stream = Some(Watched::new(match &self.tls_context {
                Some(context) => tls::Transport::tls(stream, &context.config, &context.server_name)
                    .map_err(io("tls"))?,
                None => tls::Transport::plain(stream),
            }));
        }
        let stream = self.stream.as_mut().expect("connected above");
        if let Err(e) = stream.write_all(self.head.readable()) {
            self.stream = None;
            return Err(S3Error::Io {
                context: "send head",
                kind: e.kind(),
                detail: StackStr::new(),
            });
        }
        Ok(())
    }
}

/// Reads one HTTP/1.1 response; the body lands in `body`.
fn read_response(
    stream: &mut tls::Transport,
    head: &mut FixedBuf,
    body: &mut FixedBuf,
) -> Result<Response, S3Error> {
    // Read until end of head.
    let head_end = loop {
        if let Some(pos) = find_head_end(head.readable()) {
            break pos;
        }
        let space = head.writable();
        if space.is_empty() {
            return Err(S3Error::Protocol("response head too large"));
        }
        let n = stream.read(space).map_err(|e| S3Error::Io {
            context: "read head",
            kind: e.kind(),
            detail: StackStr::new(),
        })?;
        if n == 0 {
            return Err(S3Error::Io {
                context: "read head",
                kind: std::io::ErrorKind::UnexpectedEof,
                detail: StackStr::new(),
            });
        }
        head.advance(n);
    };

    let response_head = parse_head(&head.readable()[..head_end])?;

    match response_head.framing {
        BodyFraming::Chunked => read_chunked_body(stream, &head.readable()[head_end..], body)?,
        BodyFraming::Empty => {}
        BodyFraming::ContentLength(content_length) => {
            let mut already = head.readable().len() - head_end;
            if content_length > body.capacity() {
                return Err(S3Error::ResponseTooLarge {
                    content_length,
                    capacity: body.capacity(),
                });
            }
            // Move any body bytes that arrived with the head.
            let take = already.min(content_length);
            let leftover = &head.readable()[head_end..head_end + take];
            assert!(body.append(leftover), "checked against capacity");
            already = take;

            while already < content_length {
                let space = body.writable();
                let want = (content_length - already).min(space.len());
                let n = stream.read(&mut space[..want]).map_err(|e| S3Error::Io {
                    context: "read body",
                    kind: e.kind(),
                    detail: StackStr::new(),
                })?;
                if n == 0 {
                    return Err(S3Error::Io {
                        context: "read body",
                        kind: std::io::ErrorKind::UnexpectedEof,
                        detail: StackStr::new(),
                    });
                }
                body.advance(n);
                already += n;
            }
        }
    }

    if !(200..300).contains(&response_head.status) {
        return Err(status_error(response_head.status, body.readable()));
    }
    Ok(Response {
        len: body.readable().len(),
        etag: response_head.etag,
        close: response_head.close,
    })
}

/// Decodes a `Transfer-Encoding: chunked` body into `body`: hex-sized chunks
/// separated by CRLF, a zero-size chunk ending the stream (trailers, if any,
/// are read to their final CRLF and dropped). The decoded body is still
/// bounded by the response buffer — a loud [`S3Error::ResponseTooLarge`], as
/// for a plain body.
fn read_chunked_body(
    stream: &mut tls::Transport,
    leftover: &[u8],
    body: &mut FixedBuf,
) -> Result<(), S3Error> {
    // Bytes that arrived with the head drain first, then the socket.
    struct Feed<'a> {
        leftover: &'a [u8],
        stream: &'a mut tls::Transport,
    }
    impl Feed<'_> {
        fn read(&mut self, out: &mut [u8]) -> Result<usize, S3Error> {
            if !self.leftover.is_empty() {
                let n = self.leftover.len().min(out.len());
                out[..n].copy_from_slice(&self.leftover[..n]);
                self.leftover = &self.leftover[n..];
                return Ok(n);
            }
            self.stream.read(out).map_err(|e| S3Error::Io {
                context: "read chunk",
                kind: e.kind(),
                detail: StackStr::new(),
            })
        }
    }
    fn fill(feed: &mut Feed, carry: &mut [u8; 512], carry_len: &mut usize) -> Result<(), S3Error> {
        let n = feed.read(&mut carry[*carry_len..])?;
        if n == 0 {
            return Err(S3Error::Io {
                context: "read chunk",
                kind: std::io::ErrorKind::UnexpectedEof,
                detail: StackStr::new(),
            });
        }
        *carry_len += n;
        Ok(())
    }
    let mut feed = Feed { leftover, stream };
    // A small carry window for chunk framing (size lines, CRLFs, trailers);
    // chunk payloads copy straight into `body`.
    let mut carry = [0u8; 512];
    let mut carry_len = 0usize;
    loop {
        // Read the size line (hex, optional extensions after ';').
        let line_end = loop {
            if let Some(p) = carry[..carry_len].windows(2).position(|w| w == b"\r\n") {
                break p;
            }
            if carry_len == carry.len() {
                return Err(S3Error::Protocol("chunk size line too long"));
            }
            fill(&mut feed, &mut carry, &mut carry_len)?;
        };
        let line = core::str::from_utf8(&carry[..line_end])
            .map_err(|_| S3Error::Protocol("non-UTF-8 chunk size"))?;
        let hex = line.split(';').next().unwrap_or("").trim();
        let size =
            usize::from_str_radix(hex, 16).map_err(|_| S3Error::Protocol("bad chunk size"))?;
        // Drop the size line from the carry.
        carry.copy_within(line_end + 2..carry_len, 0);
        carry_len -= line_end + 2;

        if size == 0 {
            // Trailers (if any) end with an empty line; the carry may already
            // hold it.
            loop {
                if carry[..carry_len].starts_with(b"\r\n")
                    || carry[..carry_len].windows(4).any(|w| w == b"\r\n\r\n")
                {
                    return Ok(());
                }
                if carry_len == carry.len() {
                    return Err(S3Error::Protocol("chunk trailers too long"));
                }
                fill(&mut feed, &mut carry, &mut carry_len)?;
            }
        }

        // Chunk payload: first whatever the carry holds, then the feed.
        let mut remaining = size;
        let from_carry = remaining.min(carry_len);
        if !body.append(&carry[..from_carry]) {
            return Err(S3Error::ResponseTooLarge {
                content_length: body.readable().len() + remaining,
                capacity: body.capacity(),
            });
        }
        carry.copy_within(from_carry..carry_len, 0);
        carry_len -= from_carry;
        remaining -= from_carry;
        while remaining > 0 {
            let space = body.writable();
            if space.is_empty() {
                return Err(S3Error::ResponseTooLarge {
                    content_length: body.readable().len() + remaining,
                    capacity: body.capacity(),
                });
            }
            let want = remaining.min(space.len());
            let n = feed.read(&mut space[..want])?;
            if n == 0 {
                return Err(S3Error::Io {
                    context: "read chunk",
                    kind: std::io::ErrorKind::UnexpectedEof,
                    detail: StackStr::new(),
                });
            }
            body.advance(n);
            remaining -= n;
        }
        // The chunk's trailing CRLF.
        while carry_len < 2 {
            fill(&mut feed, &mut carry, &mut carry_len)?;
        }
        if &carry[..2] != b"\r\n" {
            return Err(S3Error::Protocol("chunk missing its trailing CRLF"));
        }
        carry.copy_within(2..carry_len, 0);
        carry_len -= 2;
    }
}

fn find_head_end(data: &[u8]) -> Option<usize> {
    data.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
}

fn extract_xml_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = stack_format!(64, "<{}>", tag);
    let close = stack_format!(64, "</{}>", tag);
    let open_at = xml.find(open.as_str())?;
    let start = open_at + open.as_str().len();
    let end = xml[start..].find(close.as_str())? + start;
    Some(&xml[start..end])
}

fn status_error(code: u16, body: &[u8]) -> S3Error {
    let Ok(xml) = core::str::from_utf8(body) else {
        return S3Error::Status {
            code,
            service_code: StackStr::new(),
            message: stack_format!(256, "non-UTF-8 error response"),
        };
    };
    let service_code = match extract_xml_text(xml, "Code") {
        Some(text) => match decode_xml_text::<64>(text) {
            Ok(code) => code,
            Err(error) => return error,
        },
        None => StackStr::new(),
    };
    let message = match extract_xml_text(xml, "Message") {
        Some(text) => match decode_xml_text::<256>(text) {
            Ok(message) => message,
            Err(error) => return error,
        },
        None => {
            let raw = StackStr::from_str(xml);
            if raw.is_truncated() {
                return S3Error::Protocol("error response exceeds fixed diagnostic buffer");
            }
            raw
        }
    };
    S3Error::Status {
        code,
        service_code,
        message,
    }
}

fn decode_xml_text<const N: usize>(input: &str) -> Result<StackStr<N>, S3Error> {
    use core::fmt::Write;
    let mut out = StackStr::<N>::new();
    let mut rest = input;
    while let Some(at) = rest.find('&') {
        out.write_str(&rest[..at])
            .map_err(|_| S3Error::Protocol("XML text exceeds fixed buffer"))?;
        rest = &rest[at..];
        let (decoded, consumed) = if rest.starts_with("&amp;") {
            ('&', 5)
        } else if rest.starts_with("&lt;") {
            ('<', 4)
        } else if rest.starts_with("&gt;") {
            ('>', 4)
        } else if rest.starts_with("&quot;") {
            ('\"', 6)
        } else if rest.starts_with("&apos;") {
            ('\'', 6)
        } else if let Some(numeric) = rest.strip_prefix("&#") {
            let end = numeric
                .find(';')
                .ok_or(S3Error::Protocol("unterminated XML character reference"))?;
            let digits = &numeric[..end];
            let (radix, digits) = digits
                .strip_prefix(['x', 'X'])
                .map_or((10, digits), |hex| (16, hex));
            let scalar = u32::from_str_radix(digits, radix)
                .ok()
                .and_then(char::from_u32)
                .ok_or(S3Error::Protocol("invalid XML character reference"))?;
            (scalar, end + 3)
        } else {
            return Err(S3Error::Protocol("unsupported XML entity"));
        };
        out.write_char(decoded)
            .map_err(|_| S3Error::Protocol("XML text exceeds fixed buffer"))?;
        rest = &rest[consumed..];
    }
    out.write_str(rest)
        .map_err(|_| S3Error::Protocol("XML text exceeds fixed buffer"))?;
    if out.is_truncated() {
        return Err(S3Error::Protocol("XML text exceeds fixed buffer"));
    }
    Ok(out)
}

fn percent_decode<const N: usize>(input: &str) -> Result<StackStr<N>, S3Error> {
    let source = input.as_bytes();
    let mut bytes = [0u8; N];
    let (mut read, mut written) = (0usize, 0usize);
    while read < source.len() {
        if written == bytes.len() {
            return Err(S3Error::Protocol("decoded key exceeds fixed buffer"));
        }
        if source[read] == b'%' {
            if read + 2 >= source.len() {
                return Err(S3Error::Protocol("truncated percent encoding"));
            }
            bytes[written] = (hex_value(source[read + 1])? << 4) | hex_value(source[read + 2])?;
            read += 3;
        } else {
            bytes[written] = source[read];
            read += 1;
        }
        written += 1;
    }
    let text = core::str::from_utf8(&bytes[..written])
        .map_err(|_| S3Error::Protocol("decoded key is not UTF-8"))?;
    Ok(StackStr::from_str(text))
}

fn hex_value(byte: u8) -> Result<u8, S3Error> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(S3Error::Protocol("bad percent encoding")),
    }
}

fn parse_head(head: &[u8]) -> Result<ResponseHead, S3Error> {
    let text = core::str::from_utf8(head).map_err(|_| S3Error::Protocol("non-UTF-8 head"))?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().ok_or(S3Error::Protocol("empty response"))?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let persistent = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        _ => return Err(S3Error::Protocol("unsupported HTTP version")),
    };
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or(S3Error::Protocol("bad status"))?;

    let mut content_length = None;
    let mut etag = None;
    let mut chunked = false;
    let mut close = false;
    let mut keep_alive = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or(S3Error::Protocol("malformed response header"))?;
        if name.is_empty()
            || name
                .bytes()
                .any(|byte| !byte.is_ascii_alphanumeric() && !b"!#$%&'*+-.^_`|~".contains(&byte))
        {
            return Err(S3Error::Protocol("malformed response header name"));
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(S3Error::Protocol("duplicate content-length header"));
            }
            content_length = Some(
                value
                    .parse()
                    .map_err(|_| S3Error::Protocol("bad content-length"))?,
            );
        } else if name.eq_ignore_ascii_case("etag") {
            if etag.is_some() {
                return Err(S3Error::Protocol("duplicate ETag header"));
            }
            etag = Some(EntityTag::parse(value).map_err(S3Error::Protocol)?);
        } else if name.eq_ignore_ascii_case("connection") {
            for option in value.split(',').map(str::trim) {
                if option.is_empty() {
                    return Err(S3Error::Protocol("empty connection option"));
                }
                close |= option.eq_ignore_ascii_case("close");
                keep_alive |= option.eq_ignore_ascii_case("keep-alive");
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !value.eq_ignore_ascii_case("chunked") {
                return Err(S3Error::Protocol("unsupported transfer-encoding"));
            }
            chunked = true;
        }
    }
    let framing = match (content_length, chunked) {
        (Some(_), true) => return Err(S3Error::Protocol("response has conflicting framing")),
        (Some(length), false) => BodyFraming::ContentLength(length),
        (None, true) => BodyFraming::Chunked,
        (None, false) if matches!(status, 204 | 304) => BodyFraming::Empty,
        (None, false) => return Err(S3Error::Protocol("response missing body framing")),
    };
    Ok(ResponseHead {
        status,
        etag,
        framing,
        close: close || !(persistent || keep_alive),
    })
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn atomic_block_reads_http_persistence_uses_version_and_connection_options() {
        for (head, close) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", false),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                true,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\ncOnNeCtIoN: keep-alive, CLOSE\r\n\r\n",
                true,
            ),
            ("HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n", true),
            (
                "HTTP/1.0 200 OK\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",
                false,
            ),
            (
                "HTTP/1.0 200 OK\r\nContent-Length: 0\r\nConnection: close\r\nConnection: keep-alive\r\n\r\n",
                true,
            ),
        ] {
            crate::mem::guard::forbid_alloc(|| {
                assert_eq!(parse_head(head.as_bytes()).unwrap().close, close)
            });
        }
        for head in [
            "HTTP/1.9 200 OK\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.x 200 OK\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection : close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: ,close\r\n\r\n",
        ] {
            crate::mem::guard::forbid_alloc(|| assert!(parse_head(head.as_bytes()).is_err()));
        }
    }

    fn test_config(port: u16) -> Config {
        let mut c = Config::default_dev();
        c.object_store_endpoint = format!("127.0.0.1:{port}");
        c.object_store_bucket = "testbucket".to_string();
        c.object_store_access_key = "AKIDEXAMPLE".to_string();
        c.object_store_secret_key = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string();
        c.object_store_head_bytes = 8192;
        c.object_store_response_bytes = 65536;
        c
    }

    fn fixture_clock() -> i64 {
        1_440_938_160 // 20150830T123600Z
    }

    /// One-shot mock server: accepts a single request, asserts on the head,
    /// answers with a canned response.
    fn mock_server(
        respond: &'static str,
        check: impl FnOnce(&str) + Send + 'static,
    ) -> (u16, std::thread::JoinHandle<()>) {
        let mut check = Some(check);
        mock_server_sequence(vec![respond], move |_, head| {
            check.take().unwrap()(head);
        })
    }

    fn mock_server_sequence(
        responses: Vec<&'static str>,
        mut check: impl FnMut(usize, &str) + Send + 'static,
    ) -> (u16, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            for (index, respond) in responses.into_iter().enumerate() {
                let mut head = String::new();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line
                        .to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(str::trim)
                    {
                        content_length = v.parse().unwrap();
                    }
                    let done = line == "\r\n";
                    head.push_str(&line);
                    if done {
                        break;
                    }
                }
                let mut body = vec![0u8; content_length];
                std::io::Read::read_exact(&mut reader, &mut body).unwrap();
                check(index, &head);
                stream.write_all(respond.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });
        (port, handle)
    }

    #[test]
    fn tls_round_trip() {
        // An in-process rustls server (the dependency's own server side — no
        // new dev dependency) answers one canned S3 response over TLS; the
        // client connects with object-store TLS on, trusting the checked-in
        // self-signed certificate (provenance: tests/data/README.md).
        use std::sync::Arc;
        let cert_pem = std::fs::read_to_string("tests/data/tls-test-cert.pem").unwrap();
        let key_pem = std::fs::read_to_string("tests/data/tls-test-key.pem").unwrap();
        let cert_der = {
            let mut ders = Vec::new();
            let mut in_block = false;
            let mut b64 = String::new();
            for line in cert_pem.lines() {
                let line = line.trim();
                if line.starts_with("-----BEGIN") {
                    in_block = true;
                    b64.clear();
                } else if line.starts_with("-----END") {
                    in_block = false;
                    ders.push(b64.clone());
                } else if in_block {
                    b64.push_str(line);
                }
            }
            test_b64(&ders[0])
        };
        let key_der = {
            let mut b64 = String::new();
            let mut in_block = false;
            for line in key_pem.lines() {
                let line = line.trim();
                if line.starts_with("-----BEGIN") {
                    in_block = true;
                } else if line.starts_with("-----END") {
                    in_block = false;
                } else if in_block {
                    b64.push_str(line);
                }
            }
            test_b64(&b64)
        };
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert_der)],
                rustls::pki_types::PrivateKeyDer::try_from(key_der).unwrap(),
            )
            .unwrap();
        let server_config = Arc::new(server_config);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let session = rustls::ServerConnection::new(server_config).unwrap();
            let mut tls = rustls::StreamOwned::new(session, stream);
            // Read the request head (ignore its content).
            let mut buf = [0u8; 4096];
            let mut head = Vec::new();
            loop {
                let n = std::io::Read::read(&mut tls, &mut buf).unwrap();
                head.extend_from_slice(&buf[..n]);
                if head.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            std::io::Write::write_all(
                &mut tls,
                b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\netag: \"t\"\r\n\r\nover tls!",
            )
            .unwrap();
        });
        let mut config = test_config(port);
        config.object_store_tls = true;
        config.object_store_tls_ca_file = "tests/data/tls-test-cert.pem".to_string();
        // The certificate carries an IP SAN for exactly this: `localhost`
        // may resolve to ::1 while the listener binds 127.0.0.1.
        config.object_store_endpoint = format!("127.0.0.1:{port}");
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        client.get("k", None).unwrap();
        assert_eq!(client.body_bytes(), b"over tls!");
        handle.join().unwrap();
    }

    /// Test-local base64 (the module under test has its own in tls.rs, kept
    /// private there).
    fn test_b64(text: &str) -> Vec<u8> {
        fn value(c: u8) -> u8 {
            match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => 0xFF,
            }
        }
        let mut out = Vec::new();
        let (mut acc, mut bits) = (0u32, 0u32);
        for &c in text.as_bytes() {
            if c == b'=' {
                break;
            }
            let v = value(c);
            assert_ne!(v, 0xFF);
            acc = (acc << 6) | v as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        out
    }

    #[test]
    fn chunked_bodies_decode() {
        // Two data chunks (with an extension on the first size line), a zero
        // chunk, and a trailer — the portable HTTP framing clients must accept.
        let (port, server) = mock_server(
            "HTTP/1.1 200 OK\r\netag: \"chunked\"\r\ntransfer-encoding: chunked\r\n\r\n5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nx-trailer: t\r\n\r\n",
            |_| {},
        );
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        client.get("k", None).unwrap();
        assert_eq!(client.body_bytes(), b"hello world");
        server.join().unwrap();
    }

    #[test]
    fn chunked_body_overflow_is_loud() {
        // A chunk stream larger than the response buffer must refuse, not
        // truncate: the declared capacity below is 64 KiB and the single
        // chunk claims 128 KiB.
        let mut big =
            String::from("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n20000\r\n");
        big.push_str(&"y".repeat(0x20000));
        big.push_str("\r\n0\r\n\r\n");
        let leaked: &'static str = Box::leak(big.into_boxed_str());
        let (port, server) = mock_server(leaked, |_| {});
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        let err = client.get("k", None).unwrap_err();
        assert!(matches!(err, S3Error::ResponseTooLarge { .. }), "{err:?}");
        // The mock's write may fail once the client stops reading; ignore.
        let _ = server.join();
    }

    #[test]
    fn put_uses_locked_s3_profile_and_parses_etag() {
        let (port, server) = mock_server(
            "HTTP/1.1 200 OK\r\netag: \"abc123\"\r\ncontent-length: 0\r\n\r\n",
            |head| {
                assert!(head.starts_with("PUT /testbucket/sst/000001.sst HTTP/1.1\r\n"));
                assert!(head.contains("authorization: AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"));
                assert!(head.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date"));
                assert!(head.contains("x-amz-content-sha256: "));
                assert!(head.contains("if-none-match: *"));
            },
        );
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        let etag = client
            .put(
                "sst/000001.sst",
                b"hello world",
                Precondition::IfNoneMatchAny,
            )
            .unwrap();
        assert_eq!(etag.as_str(), "\"abc123\"");
        server.join().unwrap();
    }

    #[test]
    fn profile_v1_put_request_is_byte_stable() {
        let config = test_config(1);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        client.host_header = "objects.test:443".to_string();
        client.with_clock(fixture_clock);
        let payload_hash = HexDigest::of(&sha256(b"hello world"));
        let result = client.send_head_and_connect(
            "PUT",
            "sst/000001.sst",
            "",
            11,
            payload_hash.as_str(),
            Precondition::IfNoneMatchAny,
            None,
        );
        assert!(matches!(result, Err(S3Error::Io { .. })));
        assert_eq!(
            core::str::from_utf8(client.head.readable()).unwrap(),
            concat!(
                "PUT /testbucket/sst/000001.sst HTTP/1.1\r\n",
                "host: objects.test:443\r\n",
                "x-amz-content-sha256: b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9\r\n",
                "x-amz-date: 20150830T123600Z\r\n",
                "if-none-match: *\r\n",
                "content-length: 11\r\n",
                "authorization: AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=5a87857b41f9cf593038d7b8992fc853dda4823e39a360d2d5a6765718565c6a\r\n",
                "\r\n"
            )
        );
    }

    #[test]
    fn get_reads_body_and_range_header() {
        let (port, server) = mock_server(
            "HTTP/1.1 206 Partial Content\r\ncontent-length: 5\r\netag: \"e\"\r\n\r\nhello",
            |head| {
                assert!(head.contains("range: bytes=10-14\r\n"));
            },
        );
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        let got = client
            .get("k", Some(ByteRange::new(10, 14).unwrap()))
            .unwrap();
        assert_eq!(got.len, 5);
        assert_eq!(client.body_bytes(), b"hello");
        server.join().unwrap();
    }

    #[test]
    fn endpoint_is_one_authority_for_tcp_host_and_tls() {
        let ipv4 = Endpoint::parse("objects.example:443").unwrap();
        assert_eq!(ipv4.authority, "objects.example:443");
        assert_eq!(ipv4.tls_host, "objects.example");
        let ipv6 = Endpoint::parse("[2001:db8::1]:9443").unwrap();
        assert_eq!(ipv6.authority, "[2001:db8::1]:9443");
        assert_eq!(ipv6.tls_host, "2001:db8::1");
        for malformed in [
            "https://objects.example:443",
            "objects.example",
            "objects.example:0",
            "objects.example:65536",
            "2001:db8::1:443",
            "[2001:db8::1]",
            "[not-ipv6]:443",
            "bad host:443",
            ".objects.example:443",
        ] {
            assert!(Endpoint::parse(malformed).is_err(), "{malformed}");
        }
    }

    #[test]
    fn session_token_is_a_header_safe_signed_state() {
        let mut config = test_config(1);
        config.object_store_session_token = "good\r\nbad".to_string();
        let mut budget = Budget::new(1 << 20);
        assert!(matches!(
            S3Client::new(&config, &mut budget),
            Err(S3SetupError::SessionToken)
        ));
    }

    #[test]
    fn virtual_hosted_addressing_moves_only_the_bucket() {
        let mut config = test_config(1);
        config.object_store_endpoint = "localhost:1".to_string();
        config.object_store_addressing = ObjectStoreAddressing::VirtualHosted;
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        assert_eq!(client.host_header, "testbucket.localhost:1");
        client.with_clock(fixture_clock);
        assert!(
            client
                .send_head_and_connect(
                    "GET",
                    "path/key",
                    "",
                    0,
                    EMPTY_SHA256_HEX,
                    Precondition::None,
                    None,
                )
                .is_err()
        );
        assert!(
            core::str::from_utf8(client.head.readable())
                .unwrap()
                .starts_with("GET /path/key HTTP/1.1\r\nhost: testbucket.localhost:1\r\n")
        );

        config.object_store_endpoint = "127.0.0.1:1".to_string();
        let mut budget = Budget::new(1 << 20);
        assert!(matches!(
            S3Client::new(&config, &mut budget),
            Err(S3SetupError::Addressing(_))
        ));
    }

    #[test]
    fn bucket_is_a_valid_s3_path_state() {
        let mut config = test_config(1);
        config.object_store_bucket.clear();
        let mut budget = Budget::new(1 << 20);
        assert!(matches!(
            S3Client::new(&config, &mut budget),
            Err(S3SetupError::Bucket(_))
        ));
        for bucket in ["UPPER", "ab", "-starts", "ends-", "127.0.0.1"] {
            config.object_store_bucket = bucket.to_string();
            let mut budget = Budget::new(1 << 20);
            assert!(matches!(
                S3Client::new(&config, &mut budget),
                Err(S3SetupError::Bucket(_))
            ));
        }
    }

    #[test]
    fn entity_tags_preserve_the_portable_wire_validator() {
        assert_eq!(
            EntityTag::parse("\"opaque-generation\"").unwrap().as_str(),
            "\"opaque-generation\""
        );
        for invalid in [
            "opaque-generation",
            "W/\"weak\"",
            "\"two\"\"tags\"",
            "\"line\nfeed\"",
        ] {
            assert!(EntityTag::parse(invalid).is_err(), "{invalid:?}");
        }
        assert!(ByteRange::new(9, 8).is_err());
    }

    #[test]
    fn response_framing_is_parsed_once_not_inferred_from_defaults() {
        let fixed = parse_head(b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\n\r\n").unwrap();
        assert!(matches!(fixed.framing, BodyFraming::ContentLength(7)));
        let empty = parse_head(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
        assert!(matches!(empty.framing, BodyFraming::Empty));
        for malformed in [
            b"HTTP/1.1 200 OK\r\n\r\n".as_slice(),
            b"HTTP/1.1 200 OK\r\ncontent-length: 1\r\ncontent-length: 1\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ncontent-length: 1\r\ntransfer-encoding: chunked\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nnot-a-header\r\n\r\n",
        ] {
            assert!(parse_head(malformed).is_err());
        }
    }

    #[test]
    fn standard_xml_errors_are_typed_and_decoded() {
        let error = status_error(
            412,
            b"<Error><Code>PreconditionFailed</Code><Message>a &amp; b</Message></Error>",
        );
        let S3Error::Status {
            code,
            service_code,
            message,
        } = error
        else {
            panic!("wrong error variant")
        };
        assert_eq!(code, 412);
        assert_eq!(service_code.as_str(), "PreconditionFailed");
        assert_eq!(message.as_str(), "a & b");
        assert!(
            !status_error(
                404,
                b"<Error><Code>NoSuchBucket</Code><Message>missing bucket</Message></Error>"
            )
            .is_not_found()
        );
        assert!(
            status_error(
                404,
                b"<Error><Code>NoSuchKey</Code><Message>missing key</Message></Error>"
            )
            .is_not_found()
        );
        assert_eq!(
            decode_xml_text::<32>("page&#38;&#x2F;two")
                .unwrap()
                .as_str(),
            "page&/two"
        );
    }

    #[test]
    fn maintenance_metadata_list_pages_validate_before_callbacks() {
        let config = test_config(1);
        let mut budget = Budget::new(S3Client::budget_bytes(&config));
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        for body in [
            "<ListBucketResult><IsTruncated>false</IsTruncated><Key>p/b</Key><Key>p/a</Key></ListBucketResult>",
            "<ListBucketResult><IsTruncated>false</IsTruncated><Key>p/a</Key><Key>outside/b</Key></ListBucketResult>",
            "<ListBucketResult><IsTruncated>false</IsTruncated><Key>p/a</Key><Key>p/%GG</Key></ListBucketResult>",
            "<ListBucketResult><IsTruncated>false</IsTruncated><Key>p/a</Key><Key>p/b</Key></ListBucketResult>",
            "<ListBucketResult><IsTruncated>false</IsTruncated><Key>p/a</Key><Key>p/b</ListBucketResult>",
            "<ListBucketResult><IsTruncated>false</IsTruncated><IsTruncated>true</IsTruncated><Key>p/a</Key></ListBucketResult>",
            "<ListBucketResult><IsTruncated>true</IsTruncated><Key>p/a</Key></ListBucketResult>",
            "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken></NextContinuationToken><Key>p/a</Key></ListBucketResult>",
            "<ListBucketResult><IsTruncated>false</IsTruncated><Key>p/a</Key>",
        ] {
            client.body.clear();
            assert!(client.body.append(body.as_bytes()));
            let error = crate::mem::guard::forbid_alloc(|| {
                client.visit_list_page("p/", ListCursor::START, 1, |_| {
                    panic!("invalid page emitted a key")
                })
            });
            assert!(error.is_err(), "{body}");
        }
        client.body.clear();
        assert!(client.body.append(b"<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>same</NextContinuationToken><Key>p/b</Key></ListBucketResult>"));
        let cursor = ListCursor {
            token: Some(StackStr::from_str("same")),
            after: StackStr::from_str("p/a"),
        };
        assert!(
            crate::mem::guard::forbid_alloc(|| client.visit_list_page(
                "p/",
                cursor,
                1,
                |_| panic!("repeated cursor emitted a key")
            ))
            .is_err()
        );
    }

    #[test]
    fn malformed_list_truncation_is_rejected() {
        let (port, server) = mock_server(
            "HTTP/1.1 200 OK\r\ncontent-length: 69\r\n\r\n<ListBucketResult><IsTruncated>maybe</IsTruncated></ListBucketResult>",
            |head| {
                assert!(head.starts_with(
                    "GET /testbucket?encoding-type=url&list-type=2&prefix= HTTP/1.1\r\n"
                ));
            },
        );
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        assert!(matches!(
            client.list("", |_| {}),
            Err(S3Error::Protocol("invalid IsTruncated value"))
        ));
        server.join().unwrap();
    }

    #[test]
    fn object_key_and_list_prefix_limits_fail_before_io() {
        let config = test_config(1);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        let overlong = "x".repeat(MAX_OBJECT_KEY_BYTES + 1);
        assert!(matches!(
            client.get(&overlong, None),
            Err(S3Error::Protocol("object key exceeds S3 key limit"))
        ));
        assert!(matches!(
            client.list(&overlong, |_| {}),
            Err(S3Error::Protocol("list prefix exceeds S3 key limit"))
        ));
    }

    #[test]
    fn async_get_completes_without_a_second_request() {
        let (port, server) = mock_server(
            "HTTP/1.1 200 OK\r\ncontent-length: 5\r\netag: \"e\"\r\n\r\nhello",
            |_| {},
        );
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        client.enable_async_gets();
        let mut result = client.get("k", None);
        while matches!(result, Err(S3Error::WouldBlock)) {
            let fd = client.pending_fd().expect("pending GET keeps its socket");
            let mut event = libc::pollfd {
                fd,
                events: libc::POLLIN
                    | if client.pending_wants_write() {
                        libc::POLLOUT
                    } else {
                        0
                    },
                revents: 0,
            };
            assert!(unsafe { libc::poll(&mut event, 1, 1_000) } > 0);
            result = client.advance_pending();
        }
        assert_eq!(result.unwrap().len, 5);
        assert_eq!(client.body_bytes(), b"hello");
        assert!(!client.has_pending());
        server.join().unwrap();
    }

    #[test]
    fn malformed_async_response_clears_pending_connection() {
        let (port, server) = mock_server("NOT-HTTP\r\n\r\n", |_| {});
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        client.enable_async_gets();
        let mut result = client.get("k", None);
        while matches!(result, Err(S3Error::WouldBlock)) {
            result = client.advance_pending();
        }
        assert!(matches!(
            result,
            Err(S3Error::Protocol("unsupported HTTP version"))
        ));
        assert!(!client.has_pending());
        assert!(client.pending_fd().is_none());
        server.join().unwrap();
    }

    #[test]
    fn chunked_body_requires_final_terminator() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"0\r\n").unwrap();
        });
        let stream = TcpStream::connect(address).unwrap();
        let mut transport = tls::Transport::plain(stream);
        let mut budget = Budget::new(4096);
        let mut body = FixedBuf::new(&mut budget, "chunk", 1024).unwrap();
        assert!(matches!(
            read_chunked_body(&mut transport, &[], &mut body),
            Err(S3Error::Io {
                kind: std::io::ErrorKind::UnexpectedEof,
                ..
            })
        ));
        server.join().unwrap();
    }

    #[test]
    fn non_2xx_is_a_status_error() {
        let (port, server) = mock_server(
            "HTTP/1.1 404 Not Found\r\ncontent-length: 70\r\n\r\n<Error><Code>NoSuchKey</Code><Message>object missing</Message></Error>",
            |_| {},
        );
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        let err = client.get("missing", None).unwrap_err();
        assert!(err.is_not_found(), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn list_parses_s3_xml_and_percent_encoded_keys() {
        let xml = "<?xml version=\"1.0\"?><ListBucketResult>\
                   <IsTruncated>false</IsTruncated>\
                   <Contents><Key>wal%2F000001</Key></Contents>\
                   <Contents><Key>wal%2Fspace%20key</Key></Contents>\
                   </ListBucketResult>";
        let respond: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                xml.len(),
                xml
            )
            .into_boxed_str(),
        );
        let (port, server) =
            mock_server(respond, |head| {
                assert!(head.contains(
                    "GET /testbucket?encoding-type=url&list-type=2&prefix=wal%2F HTTP/1.1"
                ));
            });
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        let mut keys = Vec::new();
        let n = client.list("wal/", |k| keys.push(k.to_string())).unwrap();
        assert_eq!(n, 2);
        assert_eq!(keys, ["wal/000001", "wal/space key"]);
        server.join().unwrap();
    }

    #[test]
    fn list_follows_opaque_continuation_tokens() {
        fn response(xml: &str) -> &'static str {
            Box::leak(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                    xml.len(),
                    xml
                )
                .into_boxed_str(),
            )
        }
        let first = response(
            "<ListBucketResult><IsTruncated>true</IsTruncated><Contents><Key>p%2Fa</Key></Contents><NextContinuationToken>next&amp;page</NextContinuationToken></ListBucketResult>",
        );
        let second = response(
            "<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>p%2Fb</Key></Contents></ListBucketResult>",
        );
        let (port, server) = mock_server_sequence(vec![first, second], |page, head| {
            if page == 0 {
                assert!(head.contains(
                    "GET /testbucket?encoding-type=url&list-type=2&prefix=p%2F HTTP/1.1"
                ));
            } else {
                assert!(head.contains(
                    "GET /testbucket?continuation-token=next%26page&encoding-type=url&list-type=2&prefix=p%2F HTTP/1.1"
                ));
            }
        });
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        let mut keys = Vec::new();
        assert_eq!(
            client.list("p/", |key| keys.push(key.to_string())).unwrap(),
            2
        );
        assert_eq!(keys, ["p/a", "p/b"]);
        server.join().unwrap();
    }

    #[test]
    fn bounded_list_starts_after_the_last_consumed_key() {
        fn response(xml: &str) -> &'static str {
            Box::leak(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                    xml.len(),
                    xml
                )
                .into_boxed_str(),
            )
        }
        let first = response(
            "<ListBucketResult><IsTruncated>true</IsTruncated>\
             <Contents><Key>p%2Fb</Key></Contents>\
             <NextContinuationToken>next</NextContinuationToken></ListBucketResult>",
        );
        let second = response(
            "<ListBucketResult><IsTruncated>false</IsTruncated>\
             <Contents><Key>p%2Fc</Key></Contents></ListBucketResult>",
        );
        let (port, server) = mock_server_sequence(vec![first, second], |page, head| {
            let request = if page == 0 {
                "GET /testbucket?encoding-type=url&list-type=2&max-keys=2&prefix=p%2F&start-after=p%2Fa HTTP/1.1"
            } else {
                "GET /testbucket?continuation-token=next&encoding-type=url&list-type=2&max-keys=1&prefix=p%2F HTTP/1.1"
            };
            assert!(head.contains(request));
        });
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        let mut keys = Vec::new();
        assert_eq!(
            client
                .list_batch("p/", "p/a", 2, |listed| keys.push(listed.to_string()))
                .unwrap(),
            2
        );
        assert_eq!(keys, ["p/b", "p/c"]);
        server.join().unwrap();
    }

    #[test]
    fn temporary_credentials_are_signed_without_provider_branching() {
        let (port, server) = mock_server(
            "HTTP/1.1 200 OK\r\netag: \"session\"\r\ncontent-length: 0\r\n\r\n",
            |head| {
                assert!(head.contains("x-amz-security-token: temporary-token\r\n"));
                assert!(head.contains(
                    "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
                ));
            },
        );
        let mut config = test_config(port);
        config.object_store_session_token = "temporary-token".to_string();
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        client.put("key", b"value", Precondition::None).unwrap();
        server.join().unwrap();
    }
    #[test]
    fn parallel_object_http_preserves_fragmented_chunk_framing() {
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sent, received) = mpsc::channel();
        let (release, held) = mpsc::channel();
        let segments: [&[u8]; 8] = [
            b"HTTP/1.1 200 OK\r\nETag: \"chunks\"\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"3\r",
            b"\nhe",
            b"l\r",
            b"\n2\r\nlo",
            b"\r\n0\r\nX-Proof: yes\r",
            b"\n\r",
            b"\n",
        ];
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(crate::test_wait::hang()))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            for (index, segment) in segments.iter().enumerate() {
                stream.write_all(segment).unwrap();
                sent.send(index).unwrap();
                held.recv_timeout(crate::test_wait::hang()).unwrap();
            }
        });
        let config = test_config(port);
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        client.enable_async_gets();
        assert!(matches!(
            client.get("chunked", None),
            Err(S3Error::WouldBlock)
        ));
        let send_deadline = crate::test_wait::deadline();
        while client.pending_wants_write() {
            assert!(
                std::time::Instant::now() < send_deadline,
                "GET request was not sent"
            );
            assert!(matches!(client.advance_pending(), Err(S3Error::WouldBlock)));
            std::thread::yield_now();
        }
        let mut reactor = crate::io::Reactor::new(&mut budget, 1).unwrap();
        assert!(client.watch_pending(reactor.queue(), 1).unwrap());
        for index in 0..8 {
            assert_eq!(
                received.recv_timeout(crate::test_wait::hang()).unwrap(),
                index
            );
            let mut result = crate::mem::guard::forbid_alloc(|| client.advance_pending());
            if index == 7 {
                // The sender's notification does not establish socket readiness.
                // Keep the original deadline while the last bytes reach the peer.
                while matches!(result, Err(S3Error::WouldBlock)) {
                    let remaining =
                        send_deadline.saturating_duration_since(std::time::Instant::now());
                    assert!(!remaining.is_zero(), "final chunk did not arrive");
                    result = crate::mem::guard::forbid_alloc(|| {
                        assert!(reactor.poll(Some(remaining)).unwrap() > 0);
                        client.advance_pending()
                    });
                }
                assert_eq!(result.unwrap().len, 5);
            } else {
                assert!(matches!(result, Err(S3Error::WouldBlock)));
            }
            release.send(()).unwrap();
        }
        assert_eq!(client.body_bytes(), b"hello");
        assert!(!client.has_pending());
        server.join().unwrap();
    }

    /// Cancelling a watched request closes its socket, and the registration
    /// goes first, while the socket is still open. A held duplicate keeps the
    /// socket's file alive (epoll would otherwise keep reporting it), yet the
    /// reactor reports nothing for the request's token, and reconciling the
    /// slot afterwards changes nothing on the queue.
    #[test]
    fn cancelled_request_removes_its_watch_before_closing() {
        use std::os::fd::FromRawFd;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = test_config(listener.local_addr().unwrap().port());
        let mut budget = Budget::new(1 << 20);
        let mut client = S3Client::new(&config, &mut budget).unwrap();
        client.enable_async_gets();
        assert!(matches!(
            client.get("cancelled", None),
            Err(S3Error::WouldBlock)
        ));
        let (mut peer, _) = listener.accept().unwrap();
        let mut reactor = crate::io::Reactor::new(&mut budget, 2).unwrap();
        let queue = reactor.queue().clone();
        assert!(client.watch_pending(&queue, 5).unwrap());
        let socket = client.pending_fd().expect("pending GET");
        let duplicate = unsafe { libc::fcntl(socket, libc::F_DUPFD_CLOEXEC, 0) };
        assert!(duplicate >= 0, "{}", std::io::Error::last_os_error());
        let duplicate = unsafe { std::net::TcpStream::from_raw_fd(duplicate) };

        let changes = queue.changes();
        client.clear_pending();
        assert_eq!(queue.changes(), changes + 1, "the close removes the watch");
        assert!(!client.watch_pending(&queue, 5).unwrap());
        assert_eq!(queue.changes(), changes + 1, "reconciling changes nothing");
        peer.write_all(b"HTTP/1.1 200 OK\r\n").unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert!(
                reactor
                    .wait(Some(std::time::Duration::from_millis(50)))
                    .unwrap()
                    .is_empty()
            );
        });
        drop(duplicate);
    }

    #[test]
    fn parallel_object_http_rejects_broken_and_oversized_chunks() {
        for (response, capacity, oversized) in [
            (
                "HTTP/1.1 200 OK\r\nETag: \"e\"\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nhelX!0\r\n\r\n",
                32,
                false,
            ),
            (
                "HTTP/1.1 200 OK\r\nETag: \"e\"\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                4,
                true,
            ),
        ] {
            let (port, server) = mock_server(response, |_| {});
            let mut config = test_config(port);
            config.object_store_response_bytes = capacity;
            let mut budget = Budget::new(1 << 20);
            let mut client = S3Client::new(&config, &mut budget).unwrap();
            client.enable_async_gets();
            let mut result = client.get("broken", None);
            let deadline = crate::test_wait::deadline();
            while matches!(result, Err(S3Error::WouldBlock)) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "chunk decoder did not finish"
                );
                result = crate::mem::guard::forbid_alloc(|| client.advance_pending());
                std::thread::yield_now();
            }
            if oversized {
                assert!(matches!(
                    result,
                    Err(S3Error::ResponseTooLarge { capacity: 4, .. })
                ));
            } else {
                assert!(matches!(
                    result,
                    Err(S3Error::Protocol("invalid chunk terminator"))
                ));
            }
            assert!(client.pending_fd().is_none());
            assert!(!client.has_pending());
            server.join().unwrap();
        }
    }
}
