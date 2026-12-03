//! Provider-neutral durable-object contract.
//!
//! WAL upload, manifests, garbage collection, checkpoints, and the block cache
//! all speak this module's six semantics: immutable or conditional PUT,
//! whole/ranged GET, LIST, DELETE, and compare-and-swap through an ETag.  A
//! network client speaks the versioned S3-compatible profile directly; code
//! above this boundary cannot observe the endpoint implementation.
//!
//! The concrete client choice is an enum rather than a trait object. That
//! keeps dispatch allocation-free and makes the fixed startup memory budget
//! explicit while preserving one semantic interface for every durable object.

use crate::config::Config;
use crate::mem::budget::{Budget, BudgetError};
use crate::object_store::http::S3Client;
use crate::util::StackStr;

pub(crate) const ACCESS_KEY_BYTES: usize = 128;
pub(crate) const SECRET_KEY_BYTES: usize = 124;
pub(crate) const SESSION_TOKEN_BYTES: usize = 2048;
pub(crate) const CREDENTIAL_FILE_BYTES: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Credentials {
    access_key: StackStr<ACCESS_KEY_BYTES>,
    secret_key: StackStr<SECRET_KEY_BYTES>,
    session_token: StackStr<SESSION_TOKEN_BYTES>,
}

impl Credentials {
    pub(crate) fn new(
        access_key: &str,
        secret_key: &str,
        session_token: &str,
    ) -> Result<Self, &'static str> {
        if access_key.is_empty()
            || access_key.len() > ACCESS_KEY_BYTES
            || access_key.contains(['/', ','])
            || !header_value(access_key)
        {
            return Err("bad object_store_access_key");
        }
        if secret_key.is_empty() || secret_key.len() > SECRET_KEY_BYTES {
            return Err("bad object_store_secret_key");
        }
        if session_token.len() > SESSION_TOKEN_BYTES
            || (!session_token.is_empty() && !header_value(session_token))
        {
            return Err("bad object_store_session_token");
        }
        Ok(Self {
            access_key: StackStr::from_str(access_key),
            secret_key: StackStr::from_str(secret_key),
            session_token: StackStr::from_str(session_token),
        })
    }

    pub(crate) fn from_config(config: &Config) -> Result<Self, &'static str> {
        Self::new(
            &config.object_store_access_key,
            &config.object_store_secret_key,
            &config.object_store_session_token,
        )
    }

    pub(crate) fn access_key(&self) -> &str {
        self.access_key.as_str()
    }

    pub(crate) fn secret_key(&self) -> &str {
        self.secret_key.as_str()
    }

    pub(crate) fn session_token(&self) -> &str {
        self.session_token.as_str()
    }
}

fn header_value(value: &str) -> bool {
    value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CredentialFileError(StackStr<256>);

impl std::fmt::Display for CredentialFileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0.as_str())
    }
}

impl std::error::Error for CredentialFileError {}

pub(crate) fn load_credentials_file(path: &str) -> Result<Credentials, CredentialFileError> {
    use core::fmt::Write as _;
    use std::io::Read as _;

    let fail = |message: &str| CredentialFileError(StackStr::from_str(message));
    let mut file = std::fs::File::open(path).map_err(|error| {
        let mut message = StackStr::<256>::new();
        let _ = write!(
            message,
            "cannot open object-store credential file: {}",
            crate::util::IoErrorText(&error)
        );
        CredentialFileError(message)
    })?;
    let metadata = file.metadata().map_err(|error| {
        let mut message = StackStr::<256>::new();
        let _ = write!(
            message,
            "cannot inspect object-store credential file: {}",
            crate::util::IoErrorText(&error)
        );
        CredentialFileError(message)
    })?;
    if !metadata.is_file() {
        return Err(fail("object-store credential path is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.mode() & 0o077 != 0 {
            return Err(fail(
                "object-store credential file must not grant group or other permissions",
            ));
        }
    }

    let mut bytes = [0u8; CREDENTIAL_FILE_BYTES + 1];
    let mut length = 0usize;
    loop {
        if length == bytes.len() {
            return Err(fail("object-store credential file exceeds 4096 bytes"));
        }
        match file.read(&mut bytes[length..]) {
            Ok(0) => break,
            Ok(count) => length += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                let mut message = StackStr::<256>::new();
                let _ = write!(
                    message,
                    "cannot read object-store credential file: {}",
                    crate::util::IoErrorText(&error)
                );
                return Err(CredentialFileError(message));
            }
        }
    }
    let text = core::str::from_utf8(&bytes[..length])
        .map_err(|_| fail("object-store credential file is not UTF-8"))?;
    parse_credentials_file(text).map_err(fail)
}

fn parse_credentials_file(text: &str) -> Result<Credentials, &'static str> {
    let mut access_key = None;
    let mut secret_key = None;
    let mut session_token = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, value) = line
            .split_once('=')
            .ok_or("credential line must be name = value")?;
        let name = name.trim();
        let value = value.trim();
        let destination = match name {
            "access_key" => &mut access_key,
            "secret_key" => &mut secret_key,
            "session_token" => &mut session_token,
            _ => return Err("unknown object-store credential name"),
        };
        if destination.replace(value).is_some() {
            return Err("duplicate object-store credential name");
        }
    }
    Credentials::new(
        access_key.ok_or("object-store credential file requires access_key")?,
        secret_key.ok_or("object-store credential file requires secret_key")?,
        session_token.unwrap_or(""),
    )
}

/// S3 object keys are at most 1,024 bytes. Both concrete clients enforce the
/// same provider-neutral boundary before issuing or simulating an operation.
pub(crate) const MAX_OBJECT_KEY_BYTES: usize = 1024;
pub(crate) const MAX_LIST_PAGE_KEYS: usize = 1000;

/// The next page retains both the opaque provider token and the ordering check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ListCursor {
    pub(crate) token: Option<StackStr<1024>>,
    pub(crate) after: StackStr<MAX_OBJECT_KEY_BYTES>,
}

impl ListCursor {
    pub(crate) const START: Self = Self {
        token: None,
        after: StackStr::new(),
    };
}

pub mod http;
pub(crate) mod signature_v4;
pub(crate) mod sim;
pub(crate) mod tls;
pub(crate) mod traffic;
pub(crate) mod upload;

/// A strong object generation token returned by the provider.
///
/// The quoted wire form is retained verbatim: it is opaque to pos3ql and can
/// therefore round-trip through `If-Match` without giving a provider-specific
/// interpretation to its generation scheme.
#[derive(Debug, Clone, Copy)]
#[repr(transparent)]
pub struct EntityTag(StackStr<80>);

impl PartialEq for EntityTag {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for EntityTag {}

impl EntityTag {
    /// Parses the HTTP ETag form accepted by the portable compare-and-swap
    /// contract. Weak validators cannot protect a durable publish.
    pub fn parse(wire: &str) -> Result<Self, &'static str> {
        if wire.len() < 2 || wire.len() > 80 {
            return Err("bad ETag length");
        }
        if wire.starts_with("W/") {
            return Err("weak ETag cannot compare-and-swap durable state");
        }
        let bytes = wire.as_bytes();
        if bytes[0] != b'\"' || *bytes.last().unwrap() != b'\"' {
            return Err("ETag must be quoted");
        }
        if bytes[1..bytes.len() - 1]
            .iter()
            .any(|byte| *byte == b'\"' || *byte == b'\\' || *byte < 0x21 || *byte == 0x7f)
        {
            return Err("bad ETag value");
        }
        Ok(Self(StackStr::from_str(wire)))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// An inclusive byte range accepted by an object-store GET.
///
/// The constructor is the sole way to form a range, so a backwards HTTP
/// `Range` header cannot reach the S3-compatible client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    first: u64,
    last: u64,
}

impl ByteRange {
    pub fn new(first: u64, last: u64) -> Result<Self, &'static str> {
        if first > last {
            return Err("byte range ends before it starts");
        }
        Ok(Self { first, last })
    }

    pub fn first(self) -> u64 {
        self.first
    }

    pub fn last(self) -> u64 {
        self.last
    }
}

/// A condition attached to a write.
#[derive(Debug, Clone, Copy)]
pub enum Precondition<'a> {
    /// Store regardless of whether the key exists.
    None,
    /// Create only; fail if the key already exists.
    IfNoneMatchAny,
    /// Replace only the exact generation named by this ETag.
    IfMatch(&'a EntityTag),
}

/// Metadata returned with a successful object read.
#[derive(Debug)]
pub struct GetResult {
    pub len: usize,
    pub etag: EntityTag,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestAdmission {
    Open,
    Draining,
}

/// A provider-neutral operation failure.
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "error text is carried inline on the stack; boxing would heap-allocate"
)]
pub enum Error {
    /// The endpoint rejected the operation. `service_code` is the standard
    /// S3 XML error code when the response supplied one.
    Status {
        code: u16,
        service_code: StackStr<64>,
        message: StackStr<256>,
    },
    /// Connection-level failure after retries.
    Io {
        context: &'static str,
        kind: std::io::ErrorKind,
        detail: StackStr<160>,
    },
    /// Response exceeded the fixed response buffer.
    ResponseTooLarge {
        content_length: usize,
        capacity: usize,
    },
    /// An object changed while validating a successful conditional write.
    ConditionMismatch,
    /// The client received a malformed response.
    Protocol(&'static str),
    /// A non-blocking read is not yet ready (WouldBlock).
    WouldBlock,
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status {
                code,
                service_code,
                message,
            } => {
                if service_code.is_empty() {
                    write!(formatter, "object store returned {code}: {message}")
                } else {
                    write!(
                        formatter,
                        "object store returned {code} ({}): {message}",
                        service_code.as_str()
                    )
                }
            }
            Self::Io {
                context,
                kind,
                detail,
            } => {
                if detail.as_str().is_empty() {
                    write!(formatter, "object store i/o ({context}): {kind:?}")
                } else {
                    write!(
                        formatter,
                        "object store i/o ({context}): {}",
                        detail.as_str()
                    )
                }
            }
            Self::ResponseTooLarge {
                content_length,
                capacity,
            } => write!(
                formatter,
                "object store response of {content_length} bytes exceeds buffer of {capacity}"
            ),
            Self::ConditionMismatch => {
                formatter.write_str("object changed during conditional write verification")
            }
            Self::Protocol(what) => write!(formatter, "object store protocol error: {what}"),
            Self::WouldBlock => write!(formatter, "object store i/o not ready"),
        }
    }
}

impl Error {
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Status {
                code: 404,
                service_code,
                ..
            } if service_code.as_str() == "NoSuchKey"
        )
    }

    pub fn is_precondition_failed(&self) -> bool {
        matches!(
            self,
            Self::Status {
                code: 412 | 409,
                ..
            } | Self::ConditionMismatch
        )
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Status { code, .. } => matches!(code, 429 | 500 | 502 | 503 | 504),
            Self::Io { kind, .. } => !matches!(
                kind,
                std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::InvalidData
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::Unsupported
            ),
            Self::ConditionMismatch
            | Self::ResponseTooLarge { .. }
            | Self::Protocol(_)
            | Self::WouldBlock => false,
        }
    }
}

/// Startup failed before the provider-neutral client became usable.
#[derive(Debug)]
pub(crate) enum SetupError {
    Capacity(&'static str),
    Budget(BudgetError),
    S3(http::S3SetupError),
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capacity(message) => formatter.write_str(message),
            Self::Budget(error) => write!(formatter, "{error}"),
            Self::S3(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for SetupError {}

impl From<BudgetError> for SetupError {
    fn from(error: BudgetError) -> Self {
        Self::Budget(error)
    }
}

impl From<http::S3SetupError> for SetupError {
    fn from(error: http::S3SetupError) -> Self {
        Self::S3(error)
    }
}

/// One durable-object client.
///
/// The network client speaks S3-compatible HTTP; the in-process simulator
/// implements the internal semantic contract for deterministic tests.
#[allow(
    clippy::large_enum_variant,
    reason = "fixed startup client slots retain inline network state"
)]
pub(crate) enum Client {
    S3(S3Client),
    Simulator(sim::SimClient),
}

impl Client {
    pub(crate) fn budget_bytes(config: &Config) -> usize {
        if config.object_store_sim {
            config.object_store_response_bytes
        } else {
            S3Client::budget_bytes(config)
        }
    }

    pub(crate) fn new(config: &Config, budget: &mut Budget) -> Result<Self, SetupError> {
        if config.object_store_response_bytes == 0 {
            return Err(SetupError::Capacity(
                "object_store_response_bytes must be greater than zero",
            ));
        }
        if config.object_store_sim {
            Ok(Self::Simulator(sim::SimClient::new(config, budget)?))
        } else {
            Ok(Self::S3(S3Client::new(config, budget)?))
        }
    }

    pub(crate) fn replace_credentials(&mut self, credentials: Credentials) {
        if let Self::S3(client) = self {
            client.replace_credentials(credentials);
        }
    }

    pub(crate) fn credentials(&self) -> Option<Credentials> {
        match self {
            Self::S3(client) => Some(client.credentials()),
            Self::Simulator(_) => None,
        }
    }

    pub(crate) fn put(
        &mut self,
        key: &str,
        body: &[u8],
        precondition: Precondition<'_>,
    ) -> Result<EntityTag, Error> {
        match self {
            Self::S3(client) => client.put(key, body, precondition),
            Self::Simulator(client) => client.put(key, body, precondition),
        }
    }

    pub(crate) fn get(&mut self, key: &str, range: Option<ByteRange>) -> Result<GetResult, Error> {
        match self {
            Self::S3(client) => client.get(key, range),
            Self::Simulator(client) => client.get(key, range),
        }
    }

    pub(crate) fn get_readiness_probe(&mut self, key: &str) -> Result<GetResult, Error> {
        match self {
            Self::S3(client) => client.get_readiness_probe(key),
            Self::Simulator(client) => client.get(key, None),
        }
    }

    /// Bytes returned by the most recent successful GET.
    pub(crate) fn body_bytes(&self) -> &[u8] {
        match self {
            Self::S3(client) => client.body_bytes(),
            Self::Simulator(client) => client.body_bytes(),
        }
    }

    /// Maximum whole or ranged response the client can return.
    pub(crate) fn response_capacity(&self) -> usize {
        match self {
            Self::S3(client) => client.response_capacity(),
            Self::Simulator(client) => client.response_capacity(),
        }
    }

    pub(crate) fn delete(&mut self, key: &str) -> Result<(), Error> {
        match self {
            Self::S3(client) => client.delete(key),
            Self::Simulator(client) => client.delete(key),
        }
    }

    pub(crate) fn list(&mut self, prefix: &str, each: impl FnMut(&str)) -> Result<usize, Error> {
        match self {
            Self::S3(client) => client.list(prefix, each),
            Self::Simulator(client) => client.list(prefix, each),
        }
    }

    /// Lists at most `limit` logical keys strictly after `after`.
    pub(crate) fn list_batch(
        &mut self,
        prefix: &str,
        after: &str,
        limit: usize,
        each: impl FnMut(&str),
    ) -> Result<usize, Error> {
        match self {
            Self::S3(client) => client.list_batch(prefix, after, limit, each),
            Self::Simulator(client) => client.list_batch(prefix, after, limit, each),
        }
    }

    pub(crate) fn pending_fd(&self) -> Option<std::os::fd::RawFd> {
        match self {
            Self::S3(client) => client.pending_fd(),
            Self::Simulator(_) => None,
        }
    }

    /// Watches the owned request's socket on the reactor's queue; see
    /// [`S3Client::watch_pending`]. The simulator has no socket.
    pub(crate) fn watch_pending(
        &mut self,
        queue: &crate::io::ReadinessQueue,
        token: u64,
    ) -> std::io::Result<bool> {
        match self {
            Self::S3(client) => client.watch_pending(queue, token),
            Self::Simulator(_) => Ok(false),
        }
    }

    /// One bounded page, with callbacks only after the entire page validates.
    pub(crate) fn list_page(
        &mut self,
        prefix: &str,
        cursor: ListCursor,
        limit: usize,
        mut each: impl FnMut(&str),
    ) -> Result<Option<ListCursor>, Error> {
        if !(1..=MAX_LIST_PAGE_KEYS).contains(&limit) {
            return Err(Error::Protocol("invalid list page key count"));
        }
        match self {
            Self::S3(client) => client.list_page(prefix, cursor, limit, each),
            Self::Simulator(client) => {
                let mut after = cursor.after;
                let count = client.list_batch(prefix, cursor.after.as_str(), limit, |key| {
                    after = StackStr::from_str(key);
                    each(key);
                })?;
                Ok((count == limit).then_some(ListCursor {
                    token: Some(after),
                    after,
                }))
            }
        }
    }

    pub(crate) fn delete_nonblocking(&mut self, key: &str) -> Result<(), Error> {
        match self {
            Self::S3(client) => client.delete_nonblocking(key),
            Self::Simulator(client) => client.delete(key),
        }
    }

    pub(crate) fn pending_wants_write(&self) -> bool {
        match self {
            Self::S3(client) => client.pending_wants_write(),
            Self::Simulator(_) => false,
        }
    }

    pub(crate) fn begin_put(
        &mut self,
        key: &str,
        body: &[u8],
        precondition: Precondition<'_>,
    ) -> Result<EntityTag, Error> {
        match self {
            Self::S3(client) => client.begin_put(key, body, precondition),
            Self::Simulator(client) => client.put(key, body, precondition),
        }
    }

    pub(crate) fn advance_put(&mut self, body: &[u8]) -> Result<EntityTag, Error> {
        match self {
            Self::S3(client) => client.advance_put(body),
            Self::Simulator(_) => Err(Error::Protocol("simulator PUTs complete inline")),
        }
    }

    pub(crate) fn enable_async_gets(&mut self) {
        if let Self::S3(client) = self {
            client.enable_async_gets();
        }
    }

    /// Advances a pending non-blocking GET. Returns `Ok(())` when the GET
    /// completed (body is in [`Self::body_bytes`]), or `Err(WouldBlock)` when
    /// more data is needed.
    pub(crate) fn advance_get(&mut self) -> Result<GetResult, Error> {
        match self {
            Self::S3(client) => client.advance_pending(),
            Self::Simulator(_) => Err(Error::Protocol("simulator GETs complete inline")),
        }
    }

    /// Discards an incomplete response after a terminal read error.
    pub(crate) fn cancel_request(&mut self) {
        match self {
            Self::S3(client) => client.clear_pending(),
            Self::Simulator(_) => {}
        }
    }
}

/// Stable database-system identity used by logical replication. Publication
/// fencing uses a separate random process incarnation.
pub(crate) fn writer_id(config: &Config) -> u64 {
    use crate::wal::crc32c::Crc32c;

    let mut low = Crc32c::new();
    low.update(config.object_store_endpoint.as_bytes());
    low.update(config.object_store_bucket.as_bytes());
    low.update(config.object_store_prefix.as_bytes());
    low.update(config.data_dir.as_bytes());
    let mut high = Crc32c::new();
    high.update(config.data_dir.as_bytes());
    high.update(config.object_store_prefix.as_bytes());
    high.update(config.object_store_bucket.as_bytes());
    high.update(config.object_store_endpoint.as_bytes());
    (u64::from(high.finish()) << 32) | u64::from(low.finish())
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;

    #[test]
    fn credential_file_is_strict_and_allocation_free_to_load() {
        let path = std::env::temp_dir().join(format!(
            "pos3ql-credentials-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::write(
            &path,
            b"# rotated atomically\naccess_key = next-access\nsecret_key = next-secret\nsession_token = next-token\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let credentials = crate::mem::guard::forbid_alloc(|| {
            load_credentials_file(path.to_str().unwrap()).unwrap()
        });
        assert_eq!(credentials.access_key(), "next-access");
        assert_eq!(credentials.secret_key(), "next-secret");
        assert_eq!(credentials.session_token(), "next-token");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(
                load_credentials_file(path.to_str().unwrap())
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("group or other permissions")
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn missing_credential_file_reports_its_os_error_without_allocating() {
        let path =
            std::env::temp_dir().join(format!("pos3ql-missing-credentials-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let error = crate::mem::guard::forbid_alloc(|| {
            load_credentials_file(path.to_str().unwrap()).err().unwrap()
        });
        assert_eq!(
            error.to_string(),
            "cannot open object-store credential file: entity not found (os error 2)"
        );
    }

    #[test]
    fn credential_file_rejects_ambiguous_and_unsafe_input() {
        assert_eq!(
            parse_credentials_file("access_key=a\naccess_key=b\nsecret_key=s\n")
                .err()
                .unwrap(),
            "duplicate object-store credential name"
        );
        assert_eq!(
            parse_credentials_file("access_key=a\nsecret_key=s\nunexpected=value\n")
                .err()
                .unwrap(),
            "unknown object-store credential name"
        );
        assert!(Credentials::new("bad/key", "secret", "").is_err());
        assert!(Credentials::new("access", "secret", "bad\nheader").is_err());
    }

    fn simulated() -> Client {
        let mut config = Config::default_dev();
        config.object_store_sim = true;
        config.object_store_bucket = format!("object-contract-{}", std::process::id());
        sim::drop_namespace(&config.object_store_bucket);
        let _namespace = sim::open_namespace(&config.object_store_bucket, 7);
        let bytes = Client::budget_bytes(&config);
        let mut budget = Budget::new(bytes);
        let client = Client::new(&config, &mut budget).unwrap();
        assert_eq!(budget.remaining(), 0);
        let mut short = Budget::new(bytes - 1);
        let error = match Client::new(&config, &mut short) {
            Ok(_) => panic!("simulator accepted an incomplete startup reservation"),
            Err(SetupError::Budget(error)) => error,
            Err(error) => panic!("unexpected simulator setup error: {error}"),
        };
        assert_eq!(error.what, "object_store_response");
        assert_eq!(error.requested, error.remaining + 1);
        client
    }

    #[test]
    fn simulator_obeys_the_provider_neutral_contract() {
        let mut client = simulated();
        let first = client
            .put("prefix/a", b"abcdef", Precondition::IfNoneMatchAny)
            .unwrap();
        assert!(
            client
                .put("prefix/a", b"wrong", Precondition::IfNoneMatchAny)
                .unwrap_err()
                .is_precondition_failed()
        );

        let whole = client.get("prefix/a", None).unwrap();
        assert_eq!(whole.len, 6);
        assert_eq!(client.body_bytes(), b"abcdef");
        assert_eq!(whole.etag.as_str(), first.as_str());

        let range = client
            .get("prefix/a", Some(ByteRange::new(2, 4).unwrap()))
            .unwrap();
        assert_eq!(range.len, 3);
        assert_eq!(client.body_bytes(), b"cde");

        let second = client
            .put("prefix/a", b"updated", Precondition::IfMatch(&first))
            .unwrap();
        assert_ne!(second.as_str(), first.as_str());
        assert!(
            client
                .put("prefix/a", b"stale", Precondition::IfMatch(&first))
                .unwrap_err()
                .is_precondition_failed()
        );

        client.put("prefix/b", b"b", Precondition::None).unwrap();
        let mut listed = [StackStr::<32>::new(), StackStr::<32>::new()];
        let mut count = 0;
        let returned = client
            .list("prefix/", |key| {
                use core::fmt::Write;
                write!(listed[count], "{key}").unwrap();
                count += 1;
            })
            .unwrap();
        assert_eq!(returned, 2);
        assert_eq!(listed[0].as_str(), "prefix/a");
        assert_eq!(listed[1].as_str(), "prefix/b");
        let mut next = StackStr::<32>::new();
        assert_eq!(
            client
                .list_batch("prefix/", "prefix/a", 1, |key| {
                    next = StackStr::from_str(key);
                })
                .unwrap(),
            1
        );
        assert_eq!(next.as_str(), "prefix/b");

        client.delete("prefix/a").unwrap();
        assert!(client.get("prefix/a", None).unwrap_err().is_not_found());
    }

    #[test]
    fn replication_system_identity_covers_endpoint_bucket_prefix_and_journal() {
        let base = Config::default_dev();
        let baseline = writer_id(&base);
        for mutate in [
            |config: &mut Config| config.object_store_endpoint.push('x'),
            |config: &mut Config| config.object_store_bucket.push('x'),
            |config: &mut Config| config.object_store_prefix.push('x'),
            |config: &mut Config| config.data_dir.push('x'),
        ] {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert_ne!(writer_id(&changed), baseline);
        }
    }
}
